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
//!
//! Any other kind (`issue:comment-after`, `ci:green`, `release:asset`, …) is
//! unsupported, and a supported kind with bad arguments is malformed. Both
//! keep the row gated, fail-closed, and preflight warns with the reason.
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
//! Everything here is pure: document text, a clock value and an observation
//! lookup in, decisions out.

use std::collections::{BTreeMap, BTreeSet};

use agent_doc_element::{element, todo};
use agent_doc_element_backlog::backlog;

/// The item-text token that opens a condition.
pub const UNTIL_ATTR: &str = "until=";
/// The opening of a met-condition marker line.
pub const UNTIL_MET_MARKER_PREFIX: &str = "<!-- agent-doc:until-met";

/// A GitHub pull request or issue a condition names, normalized lowercase.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UntilGithubRef {
    pub owner: String,
    pub repo: String,
    pub number: u64,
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
    pub raw: String,
    pub parsed: Result<UntilCondition, UntilError>,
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

impl UntilCondition {
    /// The kind as written in the vocabulary.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Time { .. } => "time",
            Self::PrMerged(_) => "pr:merged",
            Self::IssueClosed(_) => "issue:closed",
        }
    }

    /// The canonical, whitespace-free spelling the met marker records.
    pub fn key(&self) -> String {
        match self {
            Self::Time { at } => format!("time:{}", format_utc(*at)),
            Self::PrMerged(pr) => format!("pr:merged:{}", pr.pull_url()),
            Self::IssueClosed(issue) => format!("issue:closed:{}", issue.issue_url()),
        }
    }

    /// The pull request or issue URL the observer must watch, if any.
    pub fn upstream_url(&self) -> Option<String> {
        match self {
            Self::Time { .. } => None,
            Self::PrMerged(pr) => Some(pr.pull_url()),
            Self::IssueClosed(issue) => Some(issue.issue_url()),
        }
    }

    /// The observation that makes this condition true at `now`, or `None`
    /// while it is false or unknown. `upstream(artifact, is_pull_request)`
    /// reads the observation cache: the last observed state and when it was
    /// observed. An artifact it has never observed keeps the condition false.
    pub fn evaluate(&self, now: u64, upstream: UpstreamLookup<'_>) -> Option<String> {
        let observed = |found: &UntilGithubRef, pull: bool, want: ObservedUpstream| {
            let (state, at) = upstream(found, pull)?;
            (state == want).then(|| format!("{}@{}", want.as_str(), format_utc(at)))
        };
        match self {
            Self::Time { at } => (now >= *at).then(|| format!("time-reached@{}", format_utc(now))),
            Self::PrMerged(pr) => observed(pr, true, ObservedUpstream::Merged),
            Self::IssueClosed(issue) => observed(issue, false, ObservedUpstream::Closed),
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
    /// `until-pr-merged`, `until-issue-closed`, `until-unsupported` or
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
                "unsupported condition type `{kind}` in `{}`; supported: `time:<iso>`, `pr:merged <pull URL>`, `issue:closed <issue URL>`",
                self.raw
            )),
            Err(UntilError::Malformed { reason }) => {
                Some(format!("malformed condition `{}`: {reason}", self.raw))
            }
        }
    }
}

/// Parse one condition spelling: `<kind>:<args>`, where the arguments of
/// `pr:` and `issue:` follow their verb after `:` or whitespace.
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
        "pr" | "issue" => {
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
pub fn item_until_clauses(text: &str) -> Vec<UntilClause> {
    let mut out: Vec<UntilClause> = Vec::new();
    for span in item_until_spans(text) {
        let raw = text[span].to_string();
        if !out.iter().any(|clause| clause.raw == raw) {
            let parsed = parse_condition(&raw);
            out.push(UntilClause { raw, parsed });
        }
    }
    out
}

/// The byte range in `text` of every condition [`item_until_clauses`] reads,
/// as written (the `until=` token's value, or a stays-open clause's
/// condition after the word `until`), in the same order and unparsed.
///
/// A GitHub URL inside one of these ranges is the condition's argument: the
/// event that releases the item, not evidence that its work is done. The
/// stale-item signals use the ranges to keep such a URL out of an item's
/// completion evidence (`#untilcondition`, `#operatorshouldnneed`).
pub fn item_until_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    if text.contains(UNTIL_ATTR) {
        let code: Vec<std::ops::Range<usize>> = if text.contains('`') {
            agent_doc_markdown_ast::inline_code_ranges(text)
        } else {
            Vec::new()
        };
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
                out.push(search..search + value.len());
            }
        }
    }
    for body in crate::queue_blocked::stays_open_clause_body_ranges(text) {
        if let Some(condition) = clause_condition(&text[body.clone()]) {
            out.push(body.start + condition.start..body.start + condition.end);
        }
    }
    out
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
            if !text.contains(UNTIL_ATTR) && !text.to_ascii_lowercase().contains("until") {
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

/// Cheap pre-check: whether `content` could state any condition.
pub fn may_contain_conditions(content: &str) -> bool {
    content.contains(UNTIL_ATTR) || content.to_ascii_lowercase().contains("until ")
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
    let mut out = Vec::new();
    for (item, clauses) in item_conditions_from_texts(&texts) {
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
pub fn newly_met(content: &str, now: u64, upstream: UpstreamLookup<'_>) -> Vec<UntilMet> {
    pending_conditions(content)
        .into_iter()
        .filter_map(|pending| {
            let condition = pending.clause.parsed.as_ref().ok()?;
            let observation = condition.evaluate(now, upstream)?;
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

/// Parse `https://github.com/<owner>/<repo>/<path>/<n>` (scheme optional).
pub(crate) fn parse_github_url(url: &str, path: &str) -> Option<UntilGithubRef> {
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
