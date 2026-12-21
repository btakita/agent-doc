//! `#untilcondition`: typed long-running conditions on tracked work.
//!
//! A tracked item (backlog, review or todo) may wait on a condition the
//! controller can observe without a model turn:
//!
//! - an `until=<kind>:<args>` token in the item text, such as
//!   `until=time:2026-12-07T15:00Z` or
//!   `until=pr:merged:https://github.com/o/r/pull/461`; or
//! - a stays-open clause whose body says `until <kind>:<args>`, such as
//!   `(stays open: until pr:merged https://github.com/o/r/pull/461)`.
//!
//! The vocabulary is small and typed:
//!
//! | condition | true when |
//! |---|---|
//! | `time:<iso>` | the clock reaches the instant (`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM[:SS]`, optional `Z` or `±HH:MM`; no offset means UTC) |
//! | `pr:merged <pull URL>` | the upstream observation cache records the pull request merged |
//! | `issue:closed <issue URL>` | the cache records the issue closed |
//! | `issue:comment-after <issue or pull URL> <iso>` | the cache records a conversation comment created after the instant |
//! | `ci:green <owner>/<repo>@<ref>` | the cache records the combined check status of the commit `<ref>` resolves to as success |
//! | `release:asset <owner>/<repo>@<tag> <glob>` | the cache records a release tagged `<tag>` with an asset whose name matches `<glob>` (`*`, `?`) |
//!
//! The last three are read from probe observations ([`UntilProbe`]) the
//! scheduled upstream refresh records for pending conditions only. Any other
//! kind (`pr:approved`, `deploy:done`, …) is unsupported, and a supported
//! kind with bad arguments is malformed. Both keep the row gated,
//! fail-closed, and preflight warns with the reason.
//!
//! While a condition is false the item's queue row is blocked as a clause
//! blocker (`⛔ ⟦blocked by until-<kind>⟧`): no drain, no dispatch, and the
//! closeout gate treats it as quiescent. The controller's background
//! maintenance evaluates the conditions and, when one turns true, writes the
//! observation as a durable marker line,
//! `<!-- agent-doc:until-met <item> <condition> <observation> -->`, which the
//! pure derivation reads. The row then returns to `📥` with that observation
//! as its evidence. Editing the condition changes its key, so a stale marker
//! never releases a new condition.
//!
//! An `after=` list may name an upstream artifact instead of an `#id`:
//! `after=<pull URL>` reads as `pr:merged:<url>` and `after=<issue URL>` as
//! `issue:closed:<url>`, keyed exactly like the `until=` token, so the same
//! polling, met marker and blocking apply. Its [`UntilClause::form`] is
//! [`ClauseForm::After`], so the order tree draws it as an `after` edge. Any
//! other reference there (another URL, the `owner/repo#N` short form, which
//! does not say pull request or issue) is malformed and fails closed with
//! the same warning, never a fake id.
//!
//! Everything here is pure: document text, a clock value and an observation
//! lookup in, decisions out.

use std::collections::{BTreeMap, BTreeSet};

use agent_doc_element::{element, todo};
use agent_doc_element_backlog::backlog;

/// The item-text token that opens a condition.
pub const UNTIL_ATTR: &str = "until=";

/// The dependency token whose upstream references are conditions too.
pub use backlog::AFTER_ATTR;
/// The opening of a met-condition marker line.
pub const UNTIL_MET_MARKER_PREFIX: &str = "<!-- agent-doc:until-met";
/// `#untilcondition`: how long an `open` (or failed) observation of something a
/// pending condition waits on stays fresh. The controller's scheduled upstream
/// refresh re-polls every gating pull request, issue, and probe this often, so
/// a met condition is observed within about this long plus one refresh floor.
pub const GATING_OBSERVE_TTL_SECS: u64 = 2 * 60;

/// A GitHub pull request or issue a condition names, normalized lowercase.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UntilGithubRef {
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

/// A GitHub repository a condition names, normalized lowercase.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UntilRepoRef {
    pub owner: String,
    pub repo: String,
}

/// One supported condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UntilCondition {
    /// `time:<iso>`: true once the clock reaches `at` (epoch seconds).
    Time { at: u64 },
    /// `pr:merged <url>`: true once the observation cache records it merged.
    PrMerged(UntilGithubRef),
    /// `issue:closed <url>`: true once the observation cache records it closed.
    IssueClosed(UntilGithubRef),
    /// `issue:comment-after <url> <iso>`: true once the probe cache records a
    /// conversation comment on the issue or pull request created after `after`.
    IssueCommentAfter { issue: UntilGithubRef, after: u64 },
    /// `ci:green <owner>/<repo>@<ref>`: true once the probe cache records the
    /// combined check status of the commit `git_ref` resolves to as success.
    CiGreen { repo: UntilRepoRef, git_ref: String },
    /// `release:asset <owner>/<repo>@<tag> <glob>`: true once the probe cache
    /// records the release tagged `tag` with an asset matching `glob`.
    ReleaseAsset {
        repo: UntilRepoRef,
        tag: String,
        glob: String,
    },
}

/// One thing the scheduled upstream refresh looks up for a pending
/// condition beyond a pull request's or issue's state. Its [`key`] is the
/// probe cache's key.
///
/// [`key`]: UntilProbe::key
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UntilProbe {
    /// The newest conversation comment of an issue or pull request.
    IssueComments(UntilGithubRef),
    /// The combined check status of the commit `git_ref` resolves to.
    CiStatus { repo: UntilRepoRef, git_ref: String },
    /// The assets of the release tagged `tag`.
    ReleaseAssets { repo: UntilRepoRef, tag: String },
}

/// A combined check status (GitHub's `statusCheckRollup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiState {
    Success,
    Pending,
    Failure,
    /// The commit exists but reports no checks or statuses.
    NoChecks,
    /// The ref does not resolve to a commit (yet).
    NoCommit,
}

impl CiState {
    /// GitHub's `StatusState` (`SUCCESS`, `PENDING`, `EXPECTED`, `FAILURE`,
    /// `ERROR`).
    pub fn parse_rollup(state: &str) -> Option<Self> {
        match state.trim().to_ascii_uppercase().as_str() {
            "SUCCESS" => Some(Self::Success),
            "PENDING" | "EXPECTED" => Some(Self::Pending),
            "FAILURE" | "ERROR" => Some(Self::Failure),
            _ => None,
        }
    }
}

/// What a probe observed, as the IO layer's probe cache records it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeObservation {
    /// The creation time (epoch seconds) of the newest conversation comment;
    /// `None` when there is none.
    LatestComment {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<u64>,
    },
    /// The combined check status and the commit the ref resolved to.
    Ci {
        state: CiState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// The release's asset names; `None` when no release has the tag.
    Release {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        assets: Option<Vec<String>>,
    },
}

/// The probe cache as conditions read it: the last successful observation
/// of a probe and its epoch-seconds observation time.
pub type ProbeLookup<'a> = &'a dyn Fn(&UntilProbe) -> Option<(ProbeObservation, u64)>;

/// A probe lookup that has observed nothing.
pub fn no_probes(_: &UntilProbe) -> Option<(ProbeObservation, u64)> {
    None
}

/// Why a written condition cannot be evaluated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UntilError {
    /// A kind outside the vocabulary (`ci:green`, `release:asset`, …).
    Unsupported { kind: String },
    /// A supported kind whose arguments do not parse.
    Malformed { reason: String },
}

/// The last observed state of a pull request or issue, as the IO layer's
/// observation cache reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedUpstream {
    Open,
    Merged,
    Closed,
}

impl ObservedUpstream {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

/// The observation cache as conditions read it: `(artifact, is_pull_request)`
/// to the last observed state and its epoch-seconds observation time.
pub type UpstreamLookup<'a> = &'a dyn Fn(&UntilGithubRef, bool) -> Option<(ObservedUpstream, u64)>;

/// One condition written on an item, parsed or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntilClause {
    /// The condition as written (`pr:merged:https://…`, `time:2026-12-07`).
    /// For [`ClauseForm::After`] it is the canonical key of the condition
    /// the reference reads as, or `after=<reference>` when it is malformed.
    pub raw: String,
    pub parsed: Result<UntilCondition, UntilError>,
    pub form: ClauseForm,
}

/// How an item wrote a condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClauseForm {
    /// An `until=` token or a `(stays open: until …)` clause.
    #[default]
    Until,
    /// An upstream reference in an `after=` list: `after=<pull URL>` waits
    /// for the merge, `after=<issue URL>` for the close.
    After,
}

/// A condition the controller observed true: the marker's content.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UntilMet {
    /// The tracked item id, normalized.
    pub item: String,
    /// [`UntilClause::key`] of the condition.
    pub key: String,
    /// What was observed, for the operator (`merged`, `time reached`).
    pub observation: String,
}

/// An open item's condition that no marker records met.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUntil {
    pub item: String,
    pub clause: UntilClause,
}

impl UntilGithubRef {
    fn pull_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner, self.repo, self.number
        )
    }

    fn issue_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/issues/{}",
            self.owner, self.repo, self.number
        )
    }
}

impl UntilRepoRef {
    fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

impl UntilProbe {
    /// The probe cache key: `comments:<owner>/<repo>#<n>`,
    /// `ci:<owner>/<repo>@<ref>` or `release:<owner>/<repo>@<tag>`.
    pub fn key(&self) -> String {
        match self {
            Self::IssueComments(issue) => {
                format!("comments:{}/{}#{}", issue.owner, issue.repo, issue.number)
            }
            Self::CiStatus { repo, git_ref } => format!("ci:{}@{git_ref}", repo.slug()),
            Self::ReleaseAssets { repo, tag } => format!("release:{}@{tag}", repo.slug()),
        }
    }
}

impl UntilCondition {
    /// The kind as written in the vocabulary.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Time { .. } => "time",
            Self::PrMerged(_) => "pr:merged",
            Self::IssueClosed(_) => "issue:closed",
            Self::IssueCommentAfter { .. } => "issue:comment-after",
            Self::CiGreen { .. } => "ci:green",
            Self::ReleaseAsset { .. } => "release:asset",
        }
    }

    /// The canonical, whitespace-free spelling the met marker records.
    pub fn key(&self) -> String {
        match self {
            Self::Time { at } => format!("time:{}", format_utc(*at)),
            Self::PrMerged(pr) => format!("pr:merged:{}", pr.pull_url()),
            Self::IssueClosed(issue) => format!("issue:closed:{}", issue.issue_url()),
            Self::IssueCommentAfter { issue, after } => format!(
                "issue:comment-after:{}@{}",
                issue.issue_url(),
                format_utc(*after)
            ),
            Self::CiGreen { repo, git_ref } => format!("ci:green:{}@{git_ref}", repo.slug()),
            Self::ReleaseAsset { repo, tag, glob } => {
                format!("release:asset:{}@{tag}:{glob}", repo.slug())
            }
        }
    }

    /// The pull request or issue URL the observer must watch, if any.
    pub fn upstream_url(&self) -> Option<String> {
        match self {
            Self::Time { .. } | Self::CiGreen { .. } | Self::ReleaseAsset { .. } => None,
            Self::PrMerged(pr) => Some(pr.pull_url()),
            Self::IssueClosed(issue) | Self::IssueCommentAfter { issue, .. } => {
                Some(issue.issue_url())
            }
        }
    }

    /// The probe the scheduled refresh must look up for this condition, if
    /// any (`issue:comment-after`, `ci:green`, `release:asset`).
    pub fn probe(&self) -> Option<UntilProbe> {
        match self {
            Self::Time { .. } | Self::PrMerged(_) | Self::IssueClosed(_) => None,
            Self::IssueCommentAfter { issue, .. } => Some(UntilProbe::IssueComments(issue.clone())),
            Self::CiGreen { repo, git_ref } => Some(UntilProbe::CiStatus {
                repo: repo.clone(),
                git_ref: git_ref.clone(),
            }),
            Self::ReleaseAsset { repo, tag, .. } => Some(UntilProbe::ReleaseAssets {
                repo: repo.clone(),
                tag: tag.clone(),
            }),
        }
    }

    /// The observation that makes this condition true at `now`, or `None`
    /// while it is false or unknown. `upstream(artifact, is_pull_request)`
    /// reads the observation cache: the last observed state and when it was
    /// observed. An artifact it has never observed keeps the condition false.
    /// A probe kind is never true here; see [`Self::evaluate_with`].
    pub fn evaluate(&self, now: u64, upstream: UpstreamLookup<'_>) -> Option<String> {
        self.evaluate_with(now, upstream, &no_probes)
    }

    /// [`Self::evaluate`] that also reads the probe cache: `probe(p)` is the
    /// last successful observation of `p` and when it was observed. A probe
    /// never observed keeps its condition false.
    pub fn evaluate_with(
        &self,
        now: u64,
        upstream: UpstreamLookup<'_>,
        probe: ProbeLookup<'_>,
    ) -> Option<String> {
        let observed = |found: &UntilGithubRef, pull: bool, want: ObservedUpstream| {
            let (state, at) = upstream(found, pull)?;
            (state == want).then(|| format!("{}@{}", want.as_str(), format_utc(at)))
        };
        match self {
            Self::Time { at } => (now >= *at).then(|| format!("time-reached@{}", format_utc(now))),
            Self::PrMerged(pr) => observed(pr, true, ObservedUpstream::Merged),
            Self::IssueClosed(issue) => observed(issue, false, ObservedUpstream::Closed),
            Self::IssueCommentAfter { after, .. } => match probe(&self.probe()?)? {
                (ProbeObservation::LatestComment { at: Some(at) }, _) if at > *after => {
                    Some(format!("comment@{}", format_utc(at)))
                }
                _ => None,
            },
            Self::CiGreen { .. } => match probe(&self.probe()?)? {
                (
                    ProbeObservation::Ci {
                        state: CiState::Success,
                        commit,
                    },
                    at,
                ) => Some(match commit {
                    Some(commit) => format!(
                        "success:{}@{}",
                        commit.chars().take(12).collect::<String>(),
                        format_utc(at)
                    ),
                    None => format!("success@{}", format_utc(at)),
                }),
                _ => None,
            },
            Self::ReleaseAsset { glob, .. } => match probe(&self.probe()?)? {
                (
                    ProbeObservation::Release {
                        assets: Some(assets),
                    },
                    at,
                ) => assets
                    .iter()
                    .find(|name| glob_matches(glob, name))
                    .map(|name| {
                        let name: String = name
                            .chars()
                            .map(|c| if c.is_whitespace() { '_' } else { c })
                            .collect();
                        format!("asset:{name}@{}", format_utc(at))
                    }),
                _ => None,
            },
        }
    }
}

impl UntilClause {
    /// The marker key: the canonical spelling of a parsed condition, or the
    /// raw text of one that does not parse (which no marker ever settles).
    pub fn key(&self) -> String {
        match &self.parsed {
            Ok(condition) => condition.key(),
            Err(_) => self.raw.split_whitespace().collect::<Vec<_>>().join(":"),
        }
    }

    /// The blocker label painted on the row: `until-time`,
    /// `until-pr-merged`, `until-issue-closed`, `until-issue-comment-after`,
    /// `until-ci-green`, `until-release-asset`, `until-unsupported` or
    /// `until-malformed`. It carries no `#`, so no id scanner reads it as work.
    pub fn blocker_label(&self) -> String {
        match &self.parsed {
            Ok(condition) => format!("until-{}", condition.kind().replace(':', "-")),
            Err(UntilError::Unsupported { .. }) => "until-unsupported".to_string(),
            Err(UntilError::Malformed { .. }) => "until-malformed".to_string(),
        }
    }

    /// The operator-facing reason a condition cannot be evaluated.
    pub fn diagnostic(&self) -> Option<String> {
        match &self.parsed {
            Ok(_) => None,
            Err(UntilError::Unsupported { kind }) => Some(format!(
                "unsupported condition type `{kind}` in `{}`; supported: {SUPPORTED_VOCABULARY}",
                self.raw
            )),
            Err(UntilError::Malformed { reason }) => {
                Some(format!("malformed condition `{}`: {reason}", self.raw))
            }
        }
    }
}

/// The vocabulary, as the unsupported diagnostic lists it.
pub const SUPPORTED_VOCABULARY: &str = "`time:<iso>`, `pr:merged <pull URL>`, `issue:closed <issue URL>`, `issue:comment-after <issue URL> <iso>`, `ci:green <owner>/<repo>@<ref>`, `release:asset <owner>/<repo>@<tag> <glob>`";

/// Parse one condition spelling: `<kind>:<args>`, where the arguments of
/// `pr:`, `issue:`, `ci:` and `release:` follow their verb after `:` or
/// whitespace. In the whitespace-free token form the extra argument follows
/// after `@` (`issue:comment-after:<url>@<iso>`) or `:`
/// (`release:asset:<owner>/<repo>@<tag>:<glob>`).
pub fn parse_condition(spec: &str) -> Result<UntilCondition, UntilError> {
    let spec = spec.trim();
    let Some((kind, rest)) = spec.split_once(':') else {
        return Err(UntilError::Malformed {
            reason: "expected `<kind>:<args>`".to_string(),
        });
    };
    let kind = kind.trim().to_ascii_lowercase();
    let rest = rest.trim();
    match kind.as_str() {
        "time" => parse_instant(rest)
            .map(|at| UntilCondition::Time { at })
            .ok_or_else(|| UntilError::Malformed {
                reason: "expected an ISO-8601 instant such as `2026-12-07T15:00Z`".to_string(),
            }),
        "pr" | "issue" | "ci" | "release" => {
            let split = rest
                .char_indices()
                .find(|(_, c)| *c == ':' || c.is_whitespace())
                .map(|(at, _)| at);
            let (verb, arg) = match split {
                Some(at) => (&rest[..at], rest[at + 1..].trim()),
                None => (rest, ""),
            };
            let verb = verb.to_ascii_lowercase();
            match (kind.as_str(), verb.as_str()) {
                ("pr", "merged") => parse_github_url(arg, "pull")
                    .map(UntilCondition::PrMerged)
                    .ok_or_else(|| UntilError::Malformed {
                        reason: "expected a pull request URL `https://github.com/<owner>/<repo>/pull/<n>`"
                            .to_string(),
                    }),
                ("issue", "closed") => parse_github_url(arg, "issues")
                    .map(UntilCondition::IssueClosed)
                    .ok_or_else(|| UntilError::Malformed {
                        reason: "expected an issue URL `https://github.com/<owner>/<repo>/issues/<n>`"
                            .to_string(),
                    }),
                ("issue", "comment-after") => parse_comment_after(arg).ok_or_else(|| {
                    UntilError::Malformed {
                        reason: "expected an issue or pull request URL and an ISO-8601 instant, `issue:comment-after https://github.com/<owner>/<repo>/issues/<n> 2026-12-06T15:00Z`"
                            .to_string(),
                    }
                }),
                ("ci", "green") => parse_repo_at(arg)
                    .filter(|(_, git_ref, rest)| !git_ref.is_empty() && rest.is_empty())
                    .map(|(repo, git_ref, _)| UntilCondition::CiGreen {
                        repo,
                        git_ref: git_ref.to_string(),
                    })
                    .ok_or_else(|| UntilError::Malformed {
                        reason: "expected `<owner>/<repo>@<ref>`, such as `ci:green btakita/agent-doc@main`"
                            .to_string(),
                    }),
                ("release", "asset") => parse_release_asset(arg).ok_or_else(|| {
                    UntilError::Malformed {
                        reason: "expected the release's repository, tag and an asset glob, `release:asset <owner>/<repo>@<tag> <glob>` (or a `https://github.com/<owner>/<repo>/releases/tag/<tag>` URL), such as `release:asset btakita/agent-doc@v1.2.0 *.whl`"
                            .to_string(),
                    }
                }),
                _ => Err(UntilError::Unsupported {
                    kind: format!("{kind}:{verb}"),
                }),
            }
        }
        _ => {
            let verb: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .collect();
            let kind = if verb.is_empty() {
                kind
            } else {
                format!("{kind}:{}", verb.to_ascii_lowercase())
            };
            Err(UntilError::Unsupported { kind })
        }
    }
}

/// Every condition written on one item's text, in order: `until=` tokens
/// first, then `(stays open: until …)` clauses. A token or clause inside
/// inline code is prose about the syntax and is skipped.
///
/// An upstream reference in an `after=` list comes last, as a
/// [`ClauseForm::After`] clause ([`after_clause`]). One whose condition an
/// `until=` token on the same text already states is not repeated.
pub fn item_until_clauses(text: &str) -> Vec<UntilClause> {
    let mut out: Vec<UntilClause> = Vec::new();
    for (span, kind) in condition_spans(text) {
        let clause = match kind {
            SpanKind::After => after_clause(&text[span]),
            SpanKind::Token | SpanKind::Clause => {
                let raw = text[span].to_string();
                let parsed = parse_condition(&raw);
                UntilClause {
                    raw,
                    parsed,
                    form: ClauseForm::Until,
                }
            }
        };
        if !out.iter().any(|known| {
            known.raw == clause.raw
                || (clause.form == ClauseForm::After && known.key() == clause.key())
        }) {
            out.push(clause);
        }
    }
    out
}

/// The clause an `after=` upstream reference reads as: a pull request URL is
/// `pr:merged`, an issue URL is `issue:closed`. Anything else is malformed,
/// so it fails closed and preflight reports it (`until_condition_invalid`).
pub fn after_clause(reference: &str) -> UntilClause {
    let parsed = if let Some(pull) = parse_github_url(reference, "pull") {
        Ok(UntilCondition::PrMerged(pull))
    } else if let Some(issue) = parse_github_url(reference, "issues") {
        Ok(UntilCondition::IssueClosed(issue))
    } else if !reference.contains("://") && !reference.to_ascii_lowercase().contains("github.com/")
    {
        Err(UntilError::Malformed {
            reason: "`owner/repo#N` does not say whether it is a pull request or an issue; write its pull request URL `https://github.com/<owner>/<repo>/pull/<n>` or its issue URL `https://github.com/<owner>/<repo>/issues/<n>`"
                .to_string(),
        })
    } else {
        Err(UntilError::Malformed {
            reason: "`after=` takes a pull request URL `https://github.com/<owner>/<repo>/pull/<n>` (satisfied when it merges) or an issue URL `https://github.com/<owner>/<repo>/issues/<n>` (satisfied when it closes)"
                .to_string(),
        })
    };
    let raw = match &parsed {
        Ok(condition) => condition.key(),
        Err(_) => format!("{AFTER_ATTR}{reference}"),
    };
    UntilClause {
        raw,
        parsed,
        form: ClauseForm::After,
    }
}

/// Where a condition span was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanKind {
    /// An `until=` token's value.
    Token,
    /// A stays-open clause's condition.
    Clause,
    /// An upstream reference in an `after=` list.
    After,
}

/// Cheap pre-check: whether `text` may hold a condition token, an `until=`
/// token or an `after=` list naming an upstream reference (every reference
/// has a `/`).
fn may_state_token(text: &str) -> bool {
    text.contains(UNTIL_ATTR) || may_state_after_ref(text)
}

fn may_state_after_ref(text: &str) -> bool {
    text.match_indices(AFTER_ATTR).any(|(at, _)| {
        text[at + AFTER_ATTR.len()..]
            .split(char::is_whitespace)
            .next()
            .is_some_and(|value| value.contains('/'))
    })
}

/// The byte range in `text` of every condition [`item_until_clauses`] reads,
/// as written (the `until=` token's value, a stays-open clause's condition
/// after the word `until`, or an upstream reference in an `after=` list), in
/// the same order and unparsed.
///
/// A GitHub URL inside one of these ranges is the condition's argument: the
/// event that releases the item, not evidence that its work is done. The
/// stale-item signals use the ranges to keep such a URL out of an item's
/// completion evidence (`#untilcondition`, `#operatorshouldnneed`).
pub fn item_until_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    condition_spans(text)
        .into_iter()
        .map(|(span, _)| span)
        .collect()
}

/// The byte range in `text` of every `until=` token's value, in order: the
/// [`item_until_spans`] a row states with its own tokens, without its
/// stays-open clauses or `after=` references.
pub fn until_token_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    condition_spans(text)
        .into_iter()
        .filter(|(_, kind)| *kind == SpanKind::Token)
        .map(|(span, _)| span)
        .collect()
}

fn condition_spans(text: &str) -> Vec<(std::ops::Range<usize>, SpanKind)> {
    let mut out: Vec<(std::ops::Range<usize>, SpanKind)> = Vec::new();
    let code = |text: &str| -> Vec<std::ops::Range<usize>> {
        if text.contains('`') {
            agent_doc_markdown_ast::inline_code_ranges(text)
        } else {
            Vec::new()
        }
    };
    if text.contains(UNTIL_ATTR) {
        let code = code(text);
        let mut search = 0;
        while let Some(rel) = text[search..].find(UNTIL_ATTR) {
            let idx = search + rel;
            search = idx + UNTIL_ATTR.len();
            let boundary = text[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'));
            if !boundary || code.iter().any(|range| range.contains(&idx)) {
                continue;
            }
            let value: &str = text[search..]
                .split(|c: char| c.is_whitespace())
                .next()
                .unwrap_or("");
            let value = value.trim_end_matches([')', ',', ';', '.']);
            if !value.is_empty() {
                out.push((search..search + value.len(), SpanKind::Token));
            }
        }
    }
    for body in crate::queue_blocked::stays_open_clause_body_ranges(text) {
        if let Some(condition) = clause_condition(&text[body.clone()]) {
            out.push((
                body.start + condition.start..body.start + condition.end,
                SpanKind::Clause,
            ));
        }
    }
    if may_state_after_ref(text) {
        after_reference_spans(text, &code(text), &mut out);
    }
    out
}

/// The upstream references in `text`'s `after=` lists, read at the same
/// word boundary and list positions as [`backlog::item_after_deps`], which
/// skips exactly these. A list inside inline code is prose about the syntax.
fn after_reference_spans(
    text: &str,
    code: &[std::ops::Range<usize>],
    out: &mut Vec<(std::ops::Range<usize>, SpanKind)>,
) {
    let bytes = text.as_bytes();
    let mut search = 0;
    while let Some(rel) = text[search..].find(AFTER_ATTR) {
        let idx = search + rel;
        search = idx + AFTER_ATTR.len();
        if (idx > 0 && bytes[idx - 1].is_ascii_alphanumeric())
            || code.iter().any(|range| range.contains(&idx))
        {
            continue;
        }
        let mut at = search;
        loop {
            let rest = &text[at..];
            let len = match backlog::after_upstream_ref_len(rest) {
                Some(len) => {
                    let reference = rest[..len].trim_end_matches([')', ';', '.']);
                    if !reference.is_empty() {
                        out.push((at..at + reference.len(), SpanKind::After));
                    }
                    len
                }
                None => rest
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric() || matches!(c, '#' | '-' | '_' | '[' | ']'))
                    })
                    .unwrap_or(rest.len()),
            };
            at += len;
            match text[at..].strip_prefix(',') {
                Some(_) => at += 1,
                None => break,
            }
        }
    }
}

/// Kinds a stays-open clause may name after `until`: the vocabulary plus the
/// proposed kinds that are still unsupported, so `until ci:green …` warns
/// instead of passing as prose. An explicit `until=` token takes any kind.
const CLAUSE_KINDS: &[&str] = &["time", "pr", "issue", "ci", "release"];

/// The byte range in `body` of the typed condition a stays-open clause body
/// states after the word `until`, up to the first `;`. Only a vocabulary
/// kind (`pr:…`, `time:…`) counts, so prose such as `blocked until the
/// vendor ships` or `until https://…` stays prose.
fn clause_condition(body: &str) -> Option<std::ops::Range<usize>> {
    let lower = body.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find("until") {
        let at = from + rel;
        from = at + "until".len();
        let before_ok = lower[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let after = &body[from..];
        if !before_ok || !after.starts_with(char::is_whitespace) {
            continue;
        }
        let segment = after.split(';').next().unwrap_or("");
        let start = from + (segment.len() - segment.trim_start().len());
        let condition = segment.trim();
        let kind: String = condition
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        if CLAUSE_KINDS.contains(&kind.to_ascii_lowercase().as_str())
            && condition[kind.len()..].starts_with(':')
        {
            let condition = condition.trim_end_matches(['.', ',']).trim_end();
            return Some(start..start + condition.len());
        }
    }
    None
}

/// Every open tracked item's text, by normalized id: backlog and review
/// items (text plus continuation) and open todos. The same texts the queue's
/// blocker derivation reads.
pub fn open_item_texts(
    content: &str,
    components: &[element::Component],
) -> BTreeMap<String, Vec<String>> {
    let mut texts: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for comp in components {
        if !(element::is_backlog_component(&comp.name) || element::is_review_component(&comp.name))
        {
            continue;
        }
        let (_, items, _) = backlog::parse_items(comp.content(content));
        for item in items.into_iter().filter(|item| !item.is_done()) {
            let id = backlog::normalize_pending_id(&item.id);
            if id.is_empty() {
                continue;
            }
            let slot = texts.entry(id).or_default();
            slot.push(item.text);
            if !item.continuation.is_empty() {
                slot.push(item.continuation);
            }
        }
    }
    let todos = todo::OwnedTodoIndex::from_components(content, components);
    for id in todos.open_ids() {
        let id = backlog::normalize_pending_id(id);
        if id.is_empty() {
            continue;
        }
        if let Some(item) = todos.owning(&id) {
            texts.entry(id).or_default().push(item.text.clone());
        }
    }
    texts
}

/// The conditions each open item states, by item id; items with none are
/// absent.
pub fn item_conditions_from_texts(
    texts: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<UntilClause>> {
    let mut out: BTreeMap<String, Vec<UntilClause>> = BTreeMap::new();
    for (id, item_texts) in texts {
        for text in item_texts {
            if !may_state_token(text) && !text.to_ascii_lowercase().contains("until") {
                continue;
            }
            for clause in item_until_clauses(text) {
                let slot = out.entry(id.clone()).or_default();
                if !slot.iter().any(|known| known.raw == clause.raw) {
                    slot.push(clause);
                }
            }
        }
    }
    out
}

/// The well-formed `until=` tokens a queue row states about itself, in
/// order, then the upstream references in its `after=` lists
/// (`#untilcondition`). Stays-open clauses are tracked-item syntax and are
/// not read here. A malformed or unsupported `until=` token is left out: on
/// a queue row it is more likely prose than a gate, and the tracked-item
/// derivation still fails it closed once a `wait-…` item records it. An
/// `after=` reference is an order edge the row declares, never prose, so a
/// malformed one is kept: it fails closed and preflight reports it.
pub fn row_until_tokens(text: &str) -> Vec<UntilClause> {
    let mut out: Vec<UntilClause> = Vec::new();
    if !may_state_token(text) {
        return out;
    }
    for (span, kind) in condition_spans(text) {
        let clause = match kind {
            SpanKind::Clause => continue,
            SpanKind::After => after_clause(&text[span]),
            SpanKind::Token => {
                let raw = text[span].to_string();
                let Ok(parsed) = parse_condition(&raw) else {
                    continue;
                };
                UntilClause {
                    raw,
                    parsed: Ok(parsed),
                    form: ClauseForm::Until,
                }
            }
        };
        if !out.iter().any(|known| {
            known.raw == clause.raw
                || (clause.form == ClauseForm::After && known.key() == clause.key())
        }) {
            out.push(clause);
        }
    }
    out
}

/// `#untilcondition`: the conditions each live agent queue row states with its
/// own `until=` tokens, by the row's gate id
/// ([`crate::queue_blocked::row_gate_id`]). A row whose gate id is an open
/// tracked item is absent: that item's text decides, so a row never
/// resurrects a condition its item already released. A person's wait (`🙋`,
/// `[operator-verify]`, an `operator:` / `human:` owner) is absent too.
///
/// This is what makes a row that carries `until=pr:merged:<url>` wait for the
/// merge from the write that creates it, before the admission pass parks it
/// on a `wait-…` item, and whatever `[#…]` reference it inherited: a
/// hand-back follow-up minted under a parked origin names an origin whose
/// `wait-…` item may already be closed.
pub fn queue_row_conditions(
    content: &str,
    components: &[element::Component],
    open_tracked: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<UntilClause>> {
    let mut out: BTreeMap<String, Vec<UntilClause>> = BTreeMap::new();
    if !may_state_token(content) {
        return out;
    }
    for comp in components
        .iter()
        .filter(|comp| comp.name == element::QUEUE_COMPONENT)
    {
        let Ok(entries) = crate::document_queue::parse(comp.content(content)) else {
            continue;
        };
        for entry in entries {
            let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if !may_state_token(&prompt.text)
                || !crate::prompt_event_listener::is_agent_work_row(&prompt.text)
            {
                continue;
            }
            let Some(id) = crate::queue_blocked::row_gate_id(&prompt.text) else {
                continue;
            };
            if open_tracked.contains_key(&id) {
                continue;
            }
            for clause in row_until_tokens(&prompt.text) {
                let slot = out.entry(id.clone()).or_default();
                if !slot.iter().any(|known| known.raw == clause.raw) {
                    slot.push(clause);
                }
            }
        }
    }
    out
}

/// Cheap pre-check: whether `content` could state any condition.
pub fn may_contain_conditions(content: &str) -> bool {
    may_state_token(content) || content.to_ascii_lowercase().contains("until ")
}

/// Every open item's condition that no marker records met, in item order.
pub fn pending_conditions(content: &str) -> Vec<PendingUntil> {
    if !may_contain_conditions(content) {
        return Vec::new();
    }
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    let met = met_keys(content);
    let texts = open_item_texts(content, &components);
    let mut conditions = item_conditions_from_texts(&texts);
    // `#untilcondition`: a live agent row's own tokens are pending too, keyed
    // by its gate id, so settlement writes the marker that releases it.
    conditions.extend(queue_row_conditions(content, &components, &texts));
    let mut out = Vec::new();
    for (item, clauses) in conditions {
        for clause in clauses {
            if !met.contains(&(item.clone(), clause.key())) {
                out.push(PendingUntil {
                    item: item.clone(),
                    clause,
                });
            }
        }
    }
    out
}

/// The pending conditions that are true now, as the marker records to write.
/// A probe kind is never true here; see [`newly_met_with`].
pub fn newly_met(content: &str, now: u64, upstream: UpstreamLookup<'_>) -> Vec<UntilMet> {
    newly_met_with(content, now, upstream, &no_probes)
}

/// [`newly_met`] that also reads the probe cache.
pub fn newly_met_with(
    content: &str,
    now: u64,
    upstream: UpstreamLookup<'_>,
    probe: ProbeLookup<'_>,
) -> Vec<UntilMet> {
    pending_conditions(content)
        .into_iter()
        .filter_map(|pending| {
            let condition = pending.clause.parsed.as_ref().ok()?;
            let observation = condition.evaluate_with(now, upstream, probe)?;
            Some(UntilMet {
                item: pending.item,
                key: condition.key(),
                observation,
            })
        })
        .collect()
}

/// The earliest instant a pending `time:` condition comes due, so the
/// controller can re-arm its maintenance timer for it.
pub fn earliest_pending_time(content: &str) -> Option<u64> {
    pending_conditions(content)
        .into_iter()
        .filter_map(|pending| match pending.clause.parsed {
            Ok(UntilCondition::Time { at }) => Some(at),
            _ => None,
        })
        .min()
}

/// The probes the pending conditions of `content` need observed: the
/// scheduled refresh's probe watch set. A met condition's probe leaves it.
pub fn pending_probes(content: &str) -> BTreeSet<UntilProbe> {
    pending_conditions(content)
        .into_iter()
        .filter_map(|pending| pending.clause.parsed.ok()?.probe())
        .collect()
}

/// Every met-condition marker line in `content`.
pub fn until_met_records(content: &str) -> Vec<UntilMet> {
    let mut out = Vec::new();
    for line in content.lines() {
        let Some(rest) = line.trim().strip_prefix(UNTIL_MET_MARKER_PREFIX) else {
            continue;
        };
        let body = rest.split("-->").next().unwrap_or("").trim();
        let mut words = body.splitn(3, char::is_whitespace);
        let (Some(item), Some(key)) = (words.next(), words.next()) else {
            continue;
        };
        let item = backlog::normalize_pending_id(item);
        if item.is_empty() || key.is_empty() {
            continue;
        }
        out.push(UntilMet {
            item,
            key: key.to_string(),
            observation: words.next().unwrap_or("").trim().to_string(),
        });
    }
    out
}

/// `(item, key)` of every recorded met condition.
pub fn met_keys(content: &str) -> BTreeSet<(String, String)> {
    if !content.contains(UNTIL_MET_MARKER_PREFIX) {
        return BTreeSet::new();
    }
    until_met_records(content)
        .into_iter()
        .map(|met| (met.item, met.key))
        .collect()
}

/// The marker line recording `met`.
pub fn render_until_met(met: &UntilMet) -> String {
    let observation = met.observation.replace("--", "-").replace('\n', " ");
    let observation = observation.trim();
    if observation.is_empty() {
        format!("{UNTIL_MET_MARKER_PREFIX} {} {} -->", met.item, met.key)
    } else {
        format!(
            "{UNTIL_MET_MARKER_PREFIX} {} {} {observation} -->",
            met.item, met.key
        )
    }
}

/// Insert a marker line for each of `met` that `content` does not already
/// record: after the last existing marker line, else after the frontmatter,
/// else at the top. `None` when every one is already recorded.
pub fn merge_until_met_markers(content: &str, met: &[UntilMet]) -> Option<String> {
    let recorded = met_keys(content);
    let mut lines: Vec<String> = Vec::new();
    for entry in met {
        if recorded.contains(&(entry.item.clone(), entry.key.clone())) {
            continue;
        }
        let line = render_until_met(entry);
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        return None;
    }
    let block = lines.join("\n");
    let mut offset = 0;
    let mut last_marker_end = None;
    for line in content.split_inclusive('\n') {
        offset += line.len();
        if line.trim().starts_with(UNTIL_MET_MARKER_PREFIX) {
            last_marker_end = Some(offset);
        }
    }
    if let Some(at) = last_marker_end {
        let mut out = String::with_capacity(content.len() + block.len() + 2);
        out.push_str(&content[..at]);
        if !content[..at].ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&block);
        out.push('\n');
        out.push_str(&content[at..]);
        return Some(out);
    }
    if let Some(rest) = content.strip_prefix("---\n")
        && let Some(close) = rest.find("\n---\n")
    {
        let at = 4 + close + 5;
        return Some(format!("{}\n{block}\n{}", &content[..at], &content[at..]));
    }
    Some(format!("{block}\n{content}"))
}

/// `issue:comment-after` arguments: an issue or pull request URL, then the
/// instant after whitespace, `@` or `:`. The condition is canonicalized to
/// the issue URL (GitHub numbers issues and pull requests together).
fn parse_comment_after(arg: &str) -> Option<UntilCondition> {
    let lower = arg.to_ascii_lowercase();
    let path_end = ["/issues/", "/pull/", "/pulls/"]
        .iter()
        .filter_map(|path| lower.find(path).map(|at| at + path.len()))
        .min()?;
    let digits = arg[path_end..]
        .chars()
        .take_while(char::is_ascii_digit)
        .count();
    let url_end = path_end + digits;
    let url = &arg[..url_end];
    let issue = parse_github_url(url, "issues").or_else(|| parse_github_url(url, "pull"))?;
    let rest =
        arg[url_end..].trim_start_matches(|c: char| c == '@' || c == ':' || c.is_whitespace());
    let after = parse_instant(rest)?;
    Some(UntilCondition::IssueCommentAfter { issue, after })
}

/// `<owner>/<repo>@<ref>` (optionally prefixed with `github.com/` or a
/// scheme): the repository, the ref up to the first whitespace or `:` (which
/// no git ref may contain), and the remaining text after that separator.
fn parse_repo_at(arg: &str) -> Option<(UntilRepoRef, &str, &str)> {
    let arg = arg.trim().trim_start_matches('<');
    let (repo, rest) = arg.split_once('@')?;
    let repo = parse_repo_slug(repo)?;
    let end = rest
        .find(|c: char| c == ':' || c.is_whitespace())
        .unwrap_or(rest.len());
    let git_ref = rest[..end].trim_end_matches([')', ',', ';', '>']);
    let tail = rest[end..]
        .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
        .trim();
    Some((repo, git_ref, tail))
}

/// `release:asset` arguments: `<owner>/<repo>@<tag> <glob>` or a release
/// URL `https://github.com/<owner>/<repo>/releases/tag/<tag> <glob>`; the
/// glob follows after whitespace or `:` and is one whitespace-free word.
fn parse_release_asset(arg: &str) -> Option<UntilCondition> {
    let arg = arg.trim();
    let lower = arg.to_ascii_lowercase();
    let (repo, tag, glob) = if let Some(at) = lower.find("/releases/tag/") {
        let repo = parse_repo_slug(&arg[..at])?;
        let rest = &arg[at + "/releases/tag/".len()..];
        let end = rest
            .find(|c: char| c == ':' || c.is_whitespace())
            .unwrap_or(rest.len());
        let tail = rest[end..]
            .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
            .trim();
        (repo, &rest[..end], tail)
    } else {
        parse_repo_at(arg)?
    };
    let valid_tag = !tag.is_empty() && !tag.contains(['@', '<', '>']);
    if !valid_tag || glob.is_empty() || glob.contains(char::is_whitespace) {
        return None;
    }
    Some(UntilCondition::ReleaseAsset {
        repo,
        tag: tag.to_string(),
        glob: glob.to_string(),
    })
}

/// `<owner>/<repo>`, optionally prefixed with a scheme, `www.` and
/// `github.com/`; normalized lowercase.
fn parse_repo_slug(text: &str) -> Option<UntilRepoRef> {
    let text = text.trim().trim_start_matches('<').to_ascii_lowercase();
    let text = text.as_str();
    let rest = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
        .unwrap_or(text);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let rest = rest.strip_prefix("github.com/").unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    let valid = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (valid(owner) && valid(repo)).then(|| UntilRepoRef {
        owner: owner.to_string(),
        repo: repo.to_string(),
    })
}

/// Whether `name` matches the shell-style `glob`: `*` any run of
/// characters, `?` one character, everything else literal and
/// case-sensitive.
pub fn glob_matches(glob: &str, name: &str) -> bool {
    let pattern: Vec<char> = glob.chars().collect();
    let text: Vec<char> = name.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// Parse `https://github.com/<owner>/<repo>/<path>/<n>` (scheme optional).
pub fn parse_github_url(url: &str, path: &str) -> Option<UntilGithubRef> {
    let url = url.split_whitespace().next()?;
    let url = url.trim_end_matches([')', ',', ';', '.', '>']);
    let url = url.trim_start_matches('<').to_ascii_lowercase();
    let url = url.as_str();
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let rest = rest.strip_prefix("github.com/")?;
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let kind = parts.next()?;
    let number = parts.next()?;
    let kind_ok = kind == path || (path == "pull" && kind == "pulls");
    let valid = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !kind_ok || !valid(owner) || !valid(repo) {
        return None;
    }
    let digits: String = number.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || digits.len() != number.split(['#', '?']).next()?.len() {
        return None;
    }
    Some(UntilGithubRef {
        owner: owner.to_ascii_lowercase(),
        repo: repo.to_ascii_lowercase(),
        number: digits.parse().ok()?,
    })
}

/// Parse an ISO-8601 instant: `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM[:SS]` with
/// an optional `Z` or `±HH:MM` / `±HHMM` offset. No offset means UTC.
pub fn parse_instant(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (date, time) = match raw.split_once(['T', 't']) {
        Some((date, time)) => (date, Some(time)),
        None => (raw, None),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut seconds = days_from_civil(year, month, day) * 86_400;
    if let Some(time) = time {
        let (clock, offset) = if let Some(clock) = time.strip_suffix(['Z', 'z']) {
            (clock, 0)
        } else if let Some(at) = time.rfind(['+', '-']) {
            let sign = if time[at..].starts_with('-') { -1 } else { 1 };
            let digits: String = time[at + 1..].chars().filter(|c| *c != ':').collect();
            if digits.len() != 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let hours: i64 = digits[..2].parse().ok()?;
            let minutes: i64 = digits[2..].parse().ok()?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            (&time[..at], sign * (hours * 3_600 + minutes * 60))
        } else {
            (time, 0)
        };
        let mut fields = clock.split(':');
        let hours: i64 = fields.next()?.parse().ok()?;
        let minutes: i64 = fields.next()?.parse().ok()?;
        let secs: i64 = match fields.next() {
            Some(secs) => secs.split('.').next()?.parse().ok()?,
            None => 0,
        };
        if fields.next().is_some() || hours > 23 || minutes > 59 || secs > 60 {
            return None;
        }
        seconds += hours * 3_600 + minutes * 60 + secs - offset;
    }
    u64::try_from(seconds).ok()
}

/// `YYYY-MM-DDTHH:MM:SSZ` for epoch seconds.
pub fn format_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

/// Days from 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let yoe = year - era * 400;
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
#[path = "until_condition_tests.rs"]
mod tests;
