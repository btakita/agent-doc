//! `#prgroup`: a follow-up row sits under the pull-request head it belongs
//! to, so a queue of pull requests reads as a list of pull requests, each
//! with its own asks beneath it.
//!
//! Live shape (2026-12-14, anonymized in the tests): a queue of
//! `- ### https://github.com/<owner>/<repo>/pull/<n>` rows held 90 open
//! follow-up rows (`🙋 [#q-…] follow-up: operator: …`, and `human (…)` and
//! `agent:` ones) as column-0 siblings of those rows. Follow-up placement
//! puts a row after its origin's subtree at the origin's depth
//! ([`crate::queue_inbound`]), so every follow-up of a top-level origin
//! became a top-level row, and the pull requests could not be told from the
//! asks about them.
//!
//! A **pull-request head** is a live (unstruck) column-0 dash row whose whole
//! work text is one GitHub pull-request URL
//! ([`crate::document_queue::bare_github_artifact_url`]) and that is already
//! a heading: it has a line nested under it (a `%% … %%` comment, a child
//! row, a response tree) and no worker holds it. Such a row is its children's
//! context and is never itself dispatched, so an ask nested under it changes
//! what no reader runs. A childless URL row is pending work for the queue's
//! preset, and a claimed one is running work: a child would turn either into
//! a group label and take the work away, so neither is a head until it has
//! become a heading. A standalone action row is never a head
//! (`#parentstrike`, [`crate::followup_lift`]).
//!
//! A column-0 follow-up row **belongs to** a head of the same queue when the
//! first of these names exactly one pull request, and that pull request has
//! exactly one live head in the queue:
//!
//! 1. **Origin.** The row its `[#<origin>]` names (one row of this queue
//!    carrying that id, live or struck) is the head, lies in the head's tree,
//!    or lies in the tree of a column-0 row that names the pull request
//!    (`Implement <url> |> …`). A column-0 follow-up row says nothing about
//!    its own follow-ups here: it is placed by this same rule, and they follow
//!    it on the next round.
//! 2. **Reference.** The row's own action item names the pull request.
//!
//! A text **names** a pull request by its URL, or by `<repo>#<n>`,
//! `<repo> #<n>` or `<owner>/<repo>#<n>` for a head's repository, where
//! `<repo>` may be a **short name**: the name after one of its `-`s,
//! case-insensitive (`SDK #515` for `acme-sdk`), when exactly one head
//! repository has it and no head repository has it as its full name. A short
//! name that resolves to no single repository reads as no repository. Every
//! pull-request URL and every `#<n>` in the text must be that one pull
//! request: a text naming two, or one pull request plus an unrelated `#<n>`,
//! names none, and a bare `#<n>` alone never does. So a merge-order row
//! covering several pull requests, and a row about no pull request, keep
//! their place. Nothing is guessed from position.
//!
//! - **Placement** ([`grouped_followup_slot`]): a new follow-up row of a
//!   column-0 origin goes to its head, as the head's last child before the
//!   head's own response tree. A pull-request row that is itself the running
//!   origin is not a head yet, so its follow-ups land after it as before;
//!   self-repair groups them once the row is a heading.
//! - **Self-repair** ([`group_followups_under_heads`]): each column-0
//!   follow-up row that belongs to a head moves there with its whole subtree
//!   (answers, responses, comments), in document order. Only the indentation
//!   and the `### ` navigation heading change; a nested row carries no
//!   heading. A row whose subtree carries a worker attempt, or that the claim
//!   ledger holds, keeps its place (its claim is keyed by its nest vector),
//!   and so does a struck row, a Waiting-on-you tree, a subtree with a fenced
//!   or tab-indented line, and every row of an `agent:loop`. A column-0 row
//!   that carries the action item of a live nested follow-up row stays too:
//!   `#treefinish` reads that nested copy as delegated to it, and nesting the
//!   carrier would reopen the copy. A row whose origin is gone and that names
//!   no pull request stays where it is. A second run changes nothing.
//!
//! Closing a head keeps its asks: `queue consume --ack-text <url>` lifts the
//! open follow-up and `[operator-verify]` rows out before it strikes the head
//! (`#parentstrike`), and a struck head is never a target, so nothing moves
//! back under it.
//!
//! **Subject heads (`#subjectgroup`).** A *subject head* is a live column-0
//! dash row whose work text ends with an authored (not generated) id,
//! `- ### <subject title> [#<slug>]` (a generated `[#q-…]` is never a slug),
//! with a nested comment or child row and no worker on it. A follow-up names
//! its subject with a `subject=#<slug>` token ([`subject_token`], read the
//! way `until=` is), or inherits the subject of the tree its origin sits in.
//! A token may carry a title for a head it creates,
//! `subject=#<slug>:"<title>"` ([`subject_token_parts`]).
//! A pull-request head may be a direct child of a subject head; it then
//! takes its own asks one level deeper. A column-0 follow-up row goes to:
//!
//! 1. **Token.** The one live subject head its token names
//!    ([`subject_lookup`]: by slug, or by a renamed slug the head's rows
//!    still carry): the pull-request head inside that subject it belongs to
//!    by origin or reference, else the subject itself. A token naming no
//!    subject makes placement create the head (option B, operator
//!    2026-12-21): [`created_subject_head`] writes `- ### <title> [#<slug>]`,
//!    the operator's own shape, after the column-0 tree holding the origin,
//!    with the row under it. The head is the operator's row from then on:
//!    it is matched by slug, never by title, and never rewritten.
//!    Self-repair creates nothing; an ambiguous slug creates nothing.
//! 2. **Origin.** The innermost head whose tree holds its origin.
//! 3. **Reference.** The pull-request head its action item names.
//!
//! Grouping is per queue, and subjects do not nest.

use crate::child_row_renest::{Row, rows_of};
use crate::followup_lift::{
    direct_parent, in_waiting_tree, is_followup_row, is_response_structure,
    is_standalone_action_row, is_struck_row, line_end, subtree_last, subtree_movable, work_text,
};
use crate::self_repair::{SelfRepair, SelfRepairKind};

/// Bound on grouping rounds in one self-repair pass (each round moves every
/// row that belongs to one head).
const MAX_GROUP_ROUNDS: usize = 512;

/// The follow-up token that names a subject head (`#subjectgroup`).
const SUBJECT_ATTR: &str = "subject=";

/// A live pull-request head row: column 0, or a direct child of a subject
/// head (`#subjectgroup`).
struct Head {
    row: usize,
    /// Canonical `https://github.com/<owner>/<repo>/pull/<n>`.
    url: String,
    owner: String,
    repo: String,
    number: String,
}

/// `(owner, repo, number)` of a canonical pull-request URL.
fn pull_request_parts(url: &str) -> Option<(String, String, String)> {
    let mut parts = url.strip_prefix("https://github.com/")?.split('/');
    let (owner, repo, kind, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (kind == "pull").then(|| (owner.to_string(), repo.to_string(), number.to_string()))
}

/// A live subject head row (`#subjectgroup`).
struct Subject {
    row: usize,
    /// Lowercase slug of its trailing `[#<slug>]`.
    slug: String,
}

/// A dash row that list tooling can move or nest under.
fn is_dash_row(row: &Row<'_>) -> bool {
    row.marker == 2 && !row.tabbed && !row.fenced && row.item.is_some()
}

/// A dash row at column 0 that list tooling can move or nest under.
fn is_top_level_dash_row(row: &Row<'_>) -> bool {
    row.indent == 0 && is_dash_row(row)
}

/// Whether the live row at `index` is already a heading no worker holds:
/// unstruck, not response structure, with a line nested under it, and no
/// attempt or ledger claim on the row itself.
fn is_idle_heading(rows: &[Row<'_>], index: usize, is_claimed: &dyn Fn(&str) -> bool) -> bool {
    rows[index].item.is_some_and(|item| {
        !is_struck_row(item)
            && !is_response_structure(item)
            && has_nested_line(rows, index)
            && subtree_movable(rows, index, index, is_claimed)
    })
}

/// The lowercase `<slug>` of a subject head's trailing operator-authored
/// `[#<slug>]` (`#subjectgroup`). A generated `[#q-…]` is projection, never a
/// slug; a struck row and a row with no title before the id have none.
pub fn subject_slug(item: &str) -> Option<String> {
    if is_struck_row(item) {
        return None;
    }
    let mut text = work_text(item).trim_end();
    loop {
        let (title, id) = text.strip_suffix(']')?.rsplit_once("[#")?;
        if id.is_empty() || !id.bytes().all(slug_byte) {
            return None;
        }
        let title = title.trim_end();
        let id = id.to_ascii_lowercase();
        if id.starts_with("q-") {
            text = title;
            continue;
        }
        return (!title.is_empty()).then_some(id);
    }
}

/// A live subject head of a queue body, for readers outside placement
/// (`#subjectgroup`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubjectHeadRow {
    /// Index of the head's line in the body (one row per line).
    pub(crate) row: usize,
    /// Lowercase slug of its trailing `[#<slug>]`.
    pub(crate) slug: String,
    /// The head's title, without heading, projection and ids.
    pub(crate) title: String,
}

/// Every live subject head of the queue `body`, by the same rule placement
/// uses ([`live_subjects`]), in document order. A reader has no claim ledger,
/// so a head counts as unclaimed unless its own row carries an attempt.
pub(crate) fn live_subject_heads(body: &str) -> Vec<SubjectHeadRow> {
    if !body.contains("[#") {
        return Vec::new();
    }
    let rows = rows_of(body);
    live_subjects(&rows, &|_| false)
        .into_iter()
        .filter_map(|subject| {
            Some(SubjectHeadRow {
                row: subject.row,
                slug: subject.slug,
                title: subject_title(rows[subject.row].item?),
            })
        })
        .collect()
}

/// A row's `subject=#<slug>` token (`#subjectgroup`): the lowercase slug and
/// the title a head it creates takes, when the token carries one
/// (`subject=#<slug>:"<title>"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubjectToken {
    pub(crate) slug: String,
    pub(crate) title: Option<String>,
}

/// The one subject slug a row's `subject=#<slug>` token names
/// (`#subjectgroup`); see [`subject_token_parts`].
pub(crate) fn subject_token(text: &str) -> Option<String> {
    subject_token_parts(text).map(|token| token.slug)
}

/// The one subject a row's `subject=#<slug>` token names (`#subjectgroup`),
/// read the way `until=` is: the token starts at a word boundary, a token
/// inside inline code is prose, and the value runs to the next whitespace
/// with a trailing `)`, `,`, `;` or `.` dropped. A value without the `#`, an
/// empty slug, or two different slugs name none. The slug may be followed by
/// `:"<title>"`, closed on the same line, holding no `"`, `[`, `]` or
/// backtick and not blank; a `:` that opens no such title names none, and
/// text inside the quotes is never read as another token. A repeated slug
/// keeps its first title.
pub(crate) fn subject_token_parts(text: &str) -> Option<SubjectToken> {
    if !text.contains(SUBJECT_ATTR) {
        return None;
    }
    let code = if text.contains('`') {
        agent_doc_markdown_ast::inline_code_ranges(text)
    } else {
        Vec::new()
    };
    let mut found: Option<SubjectToken> = None;
    let mut search = 0;
    while let Some(rel) = text[search..].find(SUBJECT_ATTR) {
        let at = search + rel;
        search = at + SUBJECT_ATTR.len();
        let boundary = text[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        if !boundary || code.iter().any(|range| range.contains(&at)) {
            continue;
        }
        let (token, consumed) = subject_token_value(&text[search..])?;
        search += consumed;
        match &found {
            Some(held) if held.slug != token.slug => return None,
            Some(_) => {}
            None => found = Some(token),
        }
    }
    found
}

/// Trailing punctuation a token value drops, as `until=` does.
const TOKEN_TRAILING: [char; 4] = [')', ',', ';', '.'];

/// The token value at the start of `rest` (just after `subject=`), and the
/// bytes it spans.
fn subject_token_value(rest: &str) -> Option<(SubjectToken, usize)> {
    let after = rest.strip_prefix('#')?;
    let word_end = after.find(char::is_whitespace).unwrap_or(after.len());
    let word = &after[..word_end];
    let valid = |slug: &str| !slug.is_empty() && slug.bytes().all(slug_byte);
    let Some(colon) = word.find(':') else {
        let slug = word.trim_end_matches(TOKEN_TRAILING);
        return valid(slug).then(|| {
            let token = SubjectToken {
                slug: slug.to_ascii_lowercase(),
                title: None,
            };
            (token, 1 + word_end)
        });
    };
    let slug = &word[..colon];
    if !valid(slug) {
        return None;
    }
    let quoted = after[colon + 1..].strip_prefix('"')?;
    let close = quoted.find(['"', '\n'])?;
    let title = &quoted[..close];
    if quoted[close..].starts_with('\n')
        || title.trim().is_empty()
        || title.contains(['[', ']', '`'])
    {
        return None;
    }
    let tail_start = colon + 2 + close + 1;
    let tail = &after[tail_start..];
    let tail_end = tail.find(char::is_whitespace).unwrap_or(tail.len());
    if !tail[..tail_end].trim_end_matches(TOKEN_TRAILING).is_empty() {
        return None;
    }
    let token = SubjectToken {
        slug: slug.to_ascii_lowercase(),
        title: Some(title.split_whitespace().collect::<Vec<_>>().join(" ")),
    };
    Some((token, 1 + tail_start + tail_end))
}

/// `#subjectgroup` created head: the column-0 row agent-doc writes for a
/// slug no live head carries, in exactly the shape an operator types,
/// `- ### <title> [#<slug>]`. The title is the token's, else the slug with
/// each `-`, `_` and `.` read as a space and its first letter capitalized.
pub(crate) fn created_subject_head(slug: &str, title: Option<&str>) -> String {
    let title = title.map_or_else(
        || {
            let words = slug
                .split(['-', '_', '.'])
                .filter(|word| !word.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let mut chars = words.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        },
        str::to_string,
    );
    format!("- ### {title} [#{slug}]")
}

/// Whether the row at `index` has a direct child that makes it a heading:
/// a comment or a child row, not only its own response tree.
fn has_heading_child(rows: &[Row<'_>], index: usize) -> bool {
    let last = subtree_last(rows, index);
    (index + 1..=last).any(|at| {
        rows[at]
            .item
            .is_some_and(|item| !is_response_structure(item))
            && direct_parent(rows, at) == Some(index)
    })
}

/// Every live subject head of the queue body, in document order
/// (`#subjectgroup`).
fn live_subjects(rows: &[Row<'_>], is_claimed: &dyn Fn(&str) -> bool) -> Vec<Subject> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| is_top_level_dash_row(row))
        .filter_map(|(index, row)| {
            let item = row.item?;
            if is_standalone_action_row(item)
                || crate::document_queue::bare_github_artifact_url(item).is_some()
                || in_waiting_tree(rows, index)
                || !is_idle_heading(rows, index, is_claimed)
                || !has_heading_child(rows, index)
            {
                return None;
            }
            Some(Subject {
                row: index,
                slug: subject_slug(item)?,
            })
        })
        .collect()
}

/// What a token's slug names in one queue (`#subjectgroup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubjectLookup {
    /// The one live subject head the slug names: by its own slug, or by a
    /// renamed slug its tree's rows still carry.
    Head(usize),
    /// Two or more live heads carry the slug, or none does and two renamed
    /// heads answer it: no subject, and no head is created.
    Ambiguous,
    /// No live head carries or answers the slug: placement creates the head
    /// ([`created_subject_head`]); self-repair leaves the row.
    Missing,
}

impl SubjectLookup {
    fn head(self) -> Option<usize> {
        match self {
            Self::Head(row) => Some(row),
            Self::Ambiguous | Self::Missing => None,
        }
    }
}

/// What `slug` names among the queue's live subject heads. A slug no live
/// head carries still names the one head whose tree (below the head row)
/// holds a row, live or struck, whose own token names it: the operator
/// renamed that head's slug, and the rows it already holds are the record
/// of the rename.
fn subject_lookup(rows: &[Row<'_>], subjects: &[Subject], slug: &str) -> SubjectLookup {
    let one_of = |found: Vec<usize>| match found.as_slice() {
        [one] => SubjectLookup::Head(*one),
        [] => SubjectLookup::Missing,
        _ => SubjectLookup::Ambiguous,
    };
    let named = one_of(
        subjects
            .iter()
            .filter(|subject| subject.slug == slug)
            .map(|subject| subject.row)
            .collect(),
    );
    if named != SubjectLookup::Missing {
        return named;
    }
    one_of(
        subjects
            .iter()
            .filter(|subject| {
                (subject.row + 1..=subtree_last(rows, subject.row)).any(|at| {
                    rows[at].item.is_some_and(|item| {
                        !rows[at].fenced
                            && !is_response_structure(item)
                            && subject_token(item).as_deref() == Some(slug)
                    })
                })
            })
            .map(|subject| subject.row)
            .collect(),
    )
}

/// The column-0 row whose tree holds `index`.
fn top_ancestor(rows: &[Row<'_>], index: usize) -> usize {
    let mut at = index;
    while let Some(parent) = direct_parent(rows, at) {
        at = parent;
    }
    at
}

/// Whether `index` lies in the tree of the row at `root`.
fn in_tree(rows: &[Row<'_>], root: usize, index: usize) -> bool {
    root <= index && index <= subtree_last(rows, root)
}

/// Inside the subject at `subject`, the head a row goes to: the
/// pull-request head inside the subject that its origin or reference names,
/// else the subject itself.
fn head_in_subject(
    rows: &[Row<'_>],
    subject: usize,
    by_origin: Option<usize>,
    by_reference: Option<usize>,
) -> usize {
    [by_origin, by_reference]
        .into_iter()
        .flatten()
        .find(|&head| head != subject && in_tree(rows, subject, head))
        .unwrap_or(subject)
}

/// Whether the row at `index` has a line nested under it: a `%% … %%`
/// comment, a child row, or a response tree.
fn has_nested_line(rows: &[Row<'_>], index: usize) -> bool {
    rows[index + 1..]
        .iter()
        .find(|row| !row.blank)
        .is_some_and(|row| row.indent > rows[index].indent)
}

/// Every live pull-request head of the queue body, in document order: a
/// column-0 row, or a direct child of a subject head (`#subjectgroup`). A
/// childless URL row is pending work and a row a worker holds is running
/// work; neither is a heading yet, so neither is a head.
fn live_heads(rows: &[Row<'_>], is_claimed: &dyn Fn(&str) -> bool) -> Vec<Head> {
    let subjects = live_subjects(rows, is_claimed);
    let placed = |index: usize, row: &Row<'_>| {
        is_top_level_dash_row(row)
            || (is_dash_row(row)
                && direct_parent(rows, index)
                    .is_some_and(|parent| subjects.iter().any(|subject| subject.row == parent)))
    };
    rows.iter()
        .enumerate()
        .filter(|(index, row)| placed(*index, row))
        .filter_map(|(index, row)| {
            let item = row.item?;
            if !is_idle_heading(rows, index, is_claimed) {
                return None;
            }
            let url = crate::document_queue::bare_github_artifact_url(item)?;
            let (owner, repo, number) = pull_request_parts(&url)?;
            Some(Head {
                row: index,
                url,
                owner,
                repo,
                number,
            })
        })
        .collect()
}

fn slug_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// Every GitHub pull-request URL in `text` as `(start, end, canonical url)`.
/// The span runs to the end of the URL token, so a `#discussion_r1` fragment
/// or a `/files` suffix belongs to it.
fn pull_request_urls(text: &str) -> Vec<(usize, usize, String)> {
    const HOST: &str = "github.com/";
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = text[from..].find(HOST) {
        let host = from + found;
        from = host + HOST.len();
        let mut start = host;
        for prefix in ["https://www.", "http://www.", "https://", "http://"] {
            if text[..host].ends_with(prefix) {
                start = host - prefix.len();
                break;
            }
        }
        if start == host {
            continue;
        }
        let mut at = from;
        let segment = |at: &mut usize| {
            let begin = *at;
            while *at < bytes.len() && slug_byte(bytes[*at]) {
                *at += 1;
            }
            (*at > begin).then(|| text[begin..*at].to_string())
        };
        let Some(owner) = segment(&mut at) else {
            continue;
        };
        if bytes.get(at) != Some(&b'/') {
            continue;
        }
        at += 1;
        let Some(repo) = segment(&mut at) else {
            continue;
        };
        if !text[at..].starts_with("/pull/") {
            continue;
        }
        at += "/pull/".len();
        let digits = at;
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        if at == digits || bytes.get(at).is_some_and(|byte| byte.is_ascii_alphabetic()) {
            continue;
        }
        let number = &text[digits..at];
        let mut end = at;
        while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
            end += 1;
        }
        out.push((
            start,
            end,
            format!(
                "https://github.com/{}/{}/pull/{number}",
                owner.to_ascii_lowercase(),
                repo.to_ascii_lowercase()
            ),
        ));
        from = end.max(from);
    }
    out
}

/// The `(owner, repo)` whose short name `word` is (`#prgroup`): the
/// repository name after one of its `-`s (`sdk` for `acme-sdk`), when exactly
/// one head repository has that short name and none has it as its full name.
fn short_name_repository<'a>(word: &str, heads: &'a [Head]) -> Option<(&'a str, &'a str)> {
    if word.is_empty() || word.contains('/') || heads.iter().any(|head| head.repo == word) {
        return None;
    }
    let mut found: Option<(&str, &str)> = None;
    for head in heads {
        let short = head
            .repo
            .strip_suffix(word)
            .is_some_and(|rest| rest.ends_with('-') && rest.len() > 1);
        if !short || found == Some((&head.owner, &head.repo)) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some((&head.owner, &head.repo));
    }
    found
}

/// The one pull request `text` names, as a canonical URL (`#prgroup`): by
/// URL, or by `<repo>#<n>` / `<repo> #<n>` / `<owner>/<repo>#<n>` for one of
/// `heads`, `<repo>` a full or short name ([`short_name_repository`]).
/// `None` when it names none, names two, or also carries a `#<n>` that is not
/// that pull request.
fn named_pull_request(text: &str, heads: &[Head]) -> Option<String> {
    let urls = pull_request_urls(text);
    let mut named: Vec<String> = Vec::new();
    let mut note = |url: String| {
        if !named.contains(&url) {
            named.push(url);
        }
    };
    // The text outside the URL spans, where `#<n>` shorthand is read.
    let mut prose = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, url) in urls {
        prose.push_str(&text[cursor..start]);
        prose.push(' ');
        cursor = end;
        note(url);
    }
    prose.push_str(&text[cursor..]);
    let bytes = prose.as_bytes();
    let mut bare_numbers: Vec<&str> = Vec::new();
    for (hash, _) in prose.match_indices('#') {
        let digits = hash + 1;
        let mut end = digits;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == digits
            || bytes
                .get(end)
                .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            continue;
        }
        // `[#12]` is a row id, never a pull-request number.
        if hash > 0 && bytes[hash - 1] == b'[' {
            continue;
        }
        let number = &prose[digits..end];
        let attached = hash > 0 && (slug_byte(bytes[hash - 1]) || bytes[hash - 1] == b'/');
        let word_end = if attached {
            hash
        } else if hash > 0 && bytes[hash - 1] == b' ' {
            hash - 1
        } else {
            0
        };
        let mut word_start = word_end;
        while word_start > 0 && (slug_byte(bytes[word_start - 1]) || bytes[word_start - 1] == b'/')
        {
            word_start -= 1;
        }
        let word = prose[word_start..word_end].to_ascii_lowercase();
        let short = short_name_repository(&word, heads);
        let qualified = heads.iter().find(|head| {
            head.number == number
                && (word == head.repo
                    || word == format!("{}/{}", head.owner, head.repo)
                    || short == Some((head.owner.as_str(), head.repo.as_str())))
        });
        match qualified {
            Some(head) => note(head.url.clone()),
            // `other-repo#12`: a pull request this queue has no head for.
            None if attached => note(format!("#{word}#{number}")),
            None => bare_numbers.push(number),
        }
    }
    let [url] = named.as_slice() else {
        return None;
    };
    let (_, _, number) = pull_request_parts(url)?;
    bare_numbers
        .iter()
        .all(|bare| *bare == number)
        .then(|| url.clone())
}

/// The one live head for `url`.
fn head_for_url<'a>(heads: &'a [Head], url: &str) -> Option<&'a Head> {
    let mut found = heads.iter().filter(|head| head.url == url);
    let head = found.next()?;
    found.next().is_none().then_some(head)
}

/// The origin id a follow-up row's work text names: `[#<origin>] follow-up:
/// …`, or the legacy `` follow up on an action item from `<origin>`: … ``. A
/// legacy `queue item “label”` origin has no id.
fn origin_id_of(work: &str) -> Option<String> {
    if let Some((id, _)) = agent_doc_element_queue::followup_origin_reference(work) {
        return Some(id.to_ascii_lowercase());
    }
    let rest = work
        .trim_start()
        .strip_prefix(crate::followup_owner::FOLLOWUP_ROW_PREFIX)?
        .strip_prefix('`')?;
    let close = rest.find('`')?;
    let id = rest[..close].trim_start_matches('#');
    (!id.is_empty()).then(|| id.to_ascii_lowercase())
}

/// Row indexes by the lowercase stable id each row carries
/// ([`crate::handback_followups::followup_origin_id`]): what a follow-up
/// row's `[#<origin>]` resolves against.
type RowIds = std::collections::HashMap<String, Vec<usize>>;

fn row_ids(rows: &[Row<'_>]) -> RowIds {
    let mut ids = RowIds::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(item) = row.item.filter(|_| !row.fenced) else {
            continue;
        };
        if is_response_structure(item) {
            continue;
        }
        if let Some(id) = crate::handback_followups::followup_origin_id(item) {
            ids.entry(id.to_ascii_lowercase()).or_default().push(index);
        }
    }
    ids
}

/// The head row the row's origin belongs to (rule 1).
fn head_by_origin(
    rows: &[Row<'_>],
    heads: &[Head],
    subjects: &[Subject],
    ids: &RowIds,
    index: usize,
    work: &str,
) -> Option<usize> {
    let mut matches = ids
        .get(&origin_id_of(work)?)?
        .iter()
        .filter(|at| **at != index);
    let origin_row = *matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    head_of_tree(rows, heads, subjects, origin_row)
}

/// The innermost head row (subject or pull request) whose tree holds `row`.
/// A column-0 row, or a direct child of a subject head, that is not a
/// follow-up row and names one pull request stands for that pull request's
/// head (under a subject, only a head inside it). A column-0 follow-up row
/// names none here: it is grouped by its own origin and reference.
fn head_of_tree(
    rows: &[Row<'_>],
    heads: &[Head],
    subjects: &[Subject],
    row: usize,
) -> Option<usize> {
    let mut at = row;
    loop {
        if heads.iter().any(|head| head.row == at)
            || subjects.iter().any(|subject| subject.row == at)
        {
            return Some(at);
        }
        let item = rows[at].item?;
        let top = rows[at].indent == 0;
        let parent = direct_parent(rows, at);
        let subject = parent.filter(|parent| subjects.iter().any(|subject| subject.row == *parent));
        if top && is_followup_row(item) {
            return None;
        }
        if (top || subject.is_some()) && !is_followup_row(item) {
            let named = named_pull_request(work_text(item), heads)
                .and_then(|url| head_for_url(heads, &url).map(|head| head.row))
                .filter(|&head| subject.is_none_or(|subject| in_tree(rows, subject, head)));
            if named.is_some() {
                return named;
            }
        }
        if top {
            return None;
        }
        at = parent?;
    }
}

/// The pull-request head row a follow-up's own action item names (rule 2).
fn head_by_reference(heads: &[Head], work: &str) -> Option<usize> {
    let item = crate::followup_owner::followup_row_action_item(work)?;
    head_for_url(heads, &named_pull_request(item, heads)?).map(|head| head.row)
}

/// The head row a column-0 follow-up row belongs to (`#prgroup`,
/// `#subjectgroup`): the subject its token names (narrowed to a pull-request
/// head inside it), else its origin's head, else its reference's.
fn head_of_followup(
    rows: &[Row<'_>],
    heads: &[Head],
    subjects: &[Subject],
    ids: &RowIds,
    index: usize,
) -> Option<usize> {
    let work = work_text(rows[index].item?);
    let by_origin = head_by_origin(rows, heads, subjects, ids, index, work);
    let by_reference = || head_by_reference(heads, work);
    if let Some(subject) =
        subject_token(work).and_then(|slug| subject_lookup(rows, subjects, &slug).head())
    {
        return Some(head_in_subject(rows, subject, by_origin, by_reference()));
    }
    by_origin.or_else(by_reference)
}

/// The leading spaces of a new child row of the head at `head`.
fn child_prefix(rows: &[Row<'_>], head: usize) -> String {
    " ".repeat(rows[head].indent + rows[head].marker)
}

/// Body offset where a new last child of the head at `head` is written:
/// before the head's own `**Response [#r-…]**` tree when it has one (a
/// row's response tree stays after its child rows), else after its subtree.
fn child_slot(rows: &[Row<'_>], body: &str, head: usize) -> usize {
    let last = subtree_last(rows, head);
    (head + 1..=last)
        .find(|&at| {
            rows[at]
                .item
                .is_some_and(|item| item.trim().starts_with("**Response "))
                && direct_parent(rows, at) == Some(head)
        })
        .map_or_else(|| line_end(rows, body, last), |at| rows[at].start)
}

/// Where [`grouped_followup_slot`] puts a follow-up row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupedSlot {
    /// Under a live head: the body-relative insertion offset and the line
    /// prefix of a child of that head.
    Under { at: usize, prefix: String },
    /// Under a subject head this write creates (`#subjectgroup`, option B):
    /// the head row [`created_subject_head`] writes for `slug` and `title`
    /// goes at column 0 at the body-relative offset `at`, the end of the
    /// column-0 tree that holds the origin, with the row nested under it.
    CreateSubject {
        at: usize,
        slug: String,
        title: Option<String>,
    },
}

/// Placement (`#prgroup`, `#subjectgroup`): where the follow-up row
/// `followup` of the origin at line `origin` of `body` goes when it belongs
/// to a head, or under a subject head created for its token. `None` when
/// the origin's own slot stands: `followup` is not a follow-up row, the
/// origin is in a Waiting-on-you tree, no head is named, or the origin is
/// nested (its tree keeps the row) and the row's `subject=` token names no
/// subject outside that origin's tree. A token whose slug is ambiguous
/// creates nothing.
pub fn grouped_followup_slot(body: &str, origin: usize, followup: &str) -> Option<GroupedSlot> {
    let rows = rows_of(body);
    let row = rows.get(origin)?;
    if !is_followup_row(followup) || row.item.is_none() || in_waiting_tree(&rows, origin) {
        return None;
    }
    let heads = live_heads(&rows, &|_| false);
    let subjects = live_subjects(&rows, &|_| false);
    let work = work_text(followup);
    let by_origin = head_of_tree(&rows, &heads, &subjects, origin);
    let by_reference = || head_by_reference(&heads, work);
    let token = subject_token_parts(work);
    let lookup = token
        .as_ref()
        .map(|token| subject_lookup(&rows, &subjects, &token.slug));
    let top = is_top_level_dash_row(row);
    let head = match lookup {
        Some(SubjectLookup::Head(subject)) if top || !in_tree(&rows, subject, origin) => {
            head_in_subject(&rows, subject, by_origin, by_reference())
        }
        Some(SubjectLookup::Missing) => {
            let token = token?;
            let last = subtree_last(&rows, top_ancestor(&rows, origin));
            return Some(GroupedSlot::CreateSubject {
                at: line_end(&rows, body, last),
                slug: token.slug,
                title: token.title,
            });
        }
        _ if top => by_origin.or_else(by_reference)?,
        _ => return None,
    };
    Some(GroupedSlot::Under {
        at: child_slot(&rows, body, head),
        prefix: child_prefix(&rows, head),
    })
}

/// `block` nested under a head: each line after `prefix`, the first without
/// the `### ` navigation heading a column-0 row carries.
fn nested_block(block: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(block.len() + 64);
    for (at, line) in block.split_inclusive('\n').enumerate() {
        if line.trim().is_empty() {
            out.push_str(line);
            continue;
        }
        out.push_str(prefix);
        match line.strip_prefix("- ### ").filter(|_| at == 0) {
            Some(rest) => {
                out.push_str("- ");
                out.push_str(rest);
            }
            None => out.push_str(line),
        }
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// One round: the first head with rows to take, and those rows' blocks.
fn group_round(
    rows: &[Row<'_>],
    is_claimed: &dyn Fn(&str) -> bool,
) -> Option<(usize, Vec<(usize, usize)>)> {
    let heads = live_heads(rows, is_claimed);
    let subjects = live_subjects(rows, is_claimed);
    if heads.is_empty() && subjects.is_empty() {
        return None;
    }
    let ids = row_ids(rows);
    // `#treefinish` reads a nested live follow-up row as delegated while a
    // column-0 row carries the same action item. Nesting that carrier would
    // reopen the copy, so a carrier keeps its place.
    let item_key = |item: &str| {
        let plain = crate::response_remaining::plain_text(item);
        crate::followup_owner::followup_row_action_item(&plain)
            .map(crate::response_remaining::item_key)
            .filter(|key| !key.is_empty())
    };
    let nested_keys: std::collections::HashSet<String> = rows
        .iter()
        .filter(|row| row.indent > 0 && !row.fenced)
        .filter_map(|row| row.item)
        .filter(|item| !is_struck_row(item) && is_followup_row(item))
        .filter_map(item_key)
        .collect();
    let mut target: Option<usize> = None;
    let mut blocks = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(item) = row.item else {
            continue;
        };
        if !is_top_level_dash_row(row)
            || is_struck_row(item)
            || !is_followup_row(item)
            || in_waiting_tree(rows, index)
            || item_key(item).is_some_and(|key| nested_keys.contains(&key))
        {
            continue;
        }
        let Some(head) = head_of_followup(rows, &heads, &subjects, &ids, index) else {
            continue;
        };
        if target.is_some_and(|held| held != head) {
            continue;
        }
        let last = subtree_last(rows, index);
        if !subtree_movable(rows, index, last, is_claimed) {
            continue;
        }
        target = Some(head);
        blocks.push((index, last));
    }
    target.map(|head| (head, blocks))
}

/// Move the column-0 row blocks `blocks` under the head row `head`.
fn move_blocks_under(
    body: &str,
    rows: &[Row<'_>],
    head: usize,
    blocks: &[(usize, usize)],
) -> String {
    let slot = child_slot(rows, body, head);
    let prefix = child_prefix(rows, head);
    let mut moved = String::new();
    for &(first, last) in blocks {
        moved.push_str(&nested_block(
            &body[rows[first].start..line_end(rows, body, last)],
            &prefix,
        ));
    }
    let mut out = String::with_capacity(body.len() + moved.len());
    let mut cursor = 0;
    let mut placed = false;
    let place = |out: &mut String, upto: usize, cursor: &mut usize| {
        out.push_str(&body[*cursor..upto]);
        *cursor = upto;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&moved);
    };
    for &(first, last) in blocks {
        let start = rows[first].start;
        if !placed && slot <= start {
            place(&mut out, slot, &mut cursor);
            placed = true;
        }
        out.push_str(&body[cursor..start]);
        cursor = line_end(rows, body, last);
    }
    if !placed {
        place(&mut out, slot, &mut cursor);
    }
    out.push_str(&body[cursor..]);
    out
}

fn group_in_body(
    body: &str,
    is_claimed: &dyn Fn(&str) -> bool,
    repairs: &mut Vec<SelfRepair>,
) -> String {
    let mut current = body.to_string();
    for _ in 0..MAX_GROUP_ROUNDS {
        let rows = rows_of(&current);
        let Some((head, blocks)) = group_round(&rows, is_claimed) else {
            break;
        };
        let next = move_blocks_under(&current, &rows, head, &blocks);
        if next == current {
            break;
        }
        let head_text = rows[head].item.unwrap_or_default();
        for &(first, _) in &blocks {
            repairs.push(SelfRepair {
                kind: SelfRepairKind::UngroupedFollowupRow,
                detail: format!(
                    "{} (now under {})",
                    rows[first].item.unwrap_or_default(),
                    head_text
                ),
                rewritten: None,
            });
        }
        current = next;
    }
    current
}

/// Self-repair (`#prgroup`, `#subjectgroup`): move every unclaimed column-0
/// follow-up row that belongs to a live head of its queue under that head,
/// with its subtree, in document order. `is_claimed(row)` is the claim
/// ledger's answer for a row's text; a claimed row keeps its place. An
/// `agent:loop` is never edited.
pub fn group_followups_under_heads(
    document: &str,
    is_claimed: &dyn Fn(&str) -> bool,
) -> (String, Vec<SelfRepair>) {
    let Ok(components) = agent_doc_element::element::parse(document) else {
        return (document.to_string(), Vec::new());
    };
    let mut repairs = Vec::new();
    let mut edits = Vec::new();
    for queue in components.iter().filter(|component| {
        component.name == "queue" && !crate::queue_graph::is_loop_queue(component)
    }) {
        let body = queue.content(document);
        let grouped = group_in_body(body, is_claimed, &mut repairs);
        if grouped != body {
            edits.push((queue.open_end, queue.close_start, grouped));
        }
    }
    let mut out = document.to_string();
    for (start, end, body) in edits.into_iter().rev() {
        out.replace_range(start..end, &body);
    }
    (out, repairs)
}

/// A live subject head as a read-only view draws it (`#agentworkscope`,
/// `agent:work scope=subject`). Read with this module's own head detector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectTree {
    /// Lowercase slug of the head's `[#<slug>]`.
    pub slug: String,
    /// The head's work text without its trailing ids.
    pub title: String,
    /// Work text of each live row directly under the head that is neither
    /// response structure nor a standalone action row, in document order.
    pub children: Vec<String>,
    /// Live (unstruck) operator asks anywhere in the head's tree, by
    /// `#consolidateasks`'s operator-ask rule.
    pub live_asks: usize,
}

/// Every live subject head of a queue body whose slug no other live head
/// holds, in document order (`#agentworkscope`). A projection holds no claim
/// ledger, so only a claim written on the row itself disqualifies a head.
pub fn subject_trees(body: &str) -> Vec<SubjectTree> {
    let rows = rows_of(body);
    let subjects = live_subjects(&rows, &|_| false);
    subjects
        .iter()
        .filter(|subject| {
            subjects
                .iter()
                .filter(|other| other.slug == subject.slug)
                .count()
                == 1
        })
        .map(|subject| {
            let last = subtree_last(&rows, subject.row);
            let mut children = Vec::new();
            let mut live_asks = 0;
            for at in subject.row + 1..=last {
                let Some(item) = rows[at].item else {
                    continue;
                };
                if rows[at].fenced || is_response_structure(item) || is_struck_row(item) {
                    continue;
                }
                if crate::ask_consolidation::is_operator_ask(item) {
                    live_asks += 1;
                }
                if direct_parent(&rows, at) == Some(subject.row) && !is_standalone_action_row(item)
                {
                    children.push(work_text(item).to_string());
                }
            }
            SubjectTree {
                slug: subject.slug.clone(),
                title: subject_title(rows[subject.row].item.unwrap_or("")),
                children,
                live_asks,
            }
        })
        .collect()
}

/// A subject head's work text without its trailing `[#…]` ids.
fn subject_title(item: &str) -> String {
    let mut text = work_text(item).trim_end();
    while let Some((title, _)) = text
        .strip_suffix(']')
        .and_then(|inner| inner.rsplit_once("[#"))
    {
        text = title.trim_end();
    }
    text.to_string()
}

#[cfg(test)]
#[path = "followup_group_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "subject_head_creation_tests.rs"]
mod creation_tests;
