//! `#selfcontainedresponse`: a queue response tree names the work itself.
//!
//! A slim response tree (`#handbackrowstructure`) keeps only the hand-back
//! Summary's lead and a `**Details:**` row that points at the hand-back in
//! `agent:exchange`. The operator keeps queue rows long after
//! `agent:exchange` is compacted, so that pointer can lead nowhere, and the
//! row then says what was done without saying where it is: no pull request,
//! no branch, no commit. Live 2026-12-18 (a session document): a rebased
//! pull request's tree read "successfully rebased … all applicable hosted
//! checks passed" with the pull request URL and the published head only in
//! the exchange hand-back.
//!
//! [`work_value`] lifts those references out of the sections a tree leaves
//! out (What changed, Verification, the rest of a trimmed Summary) into one
//! `**Work:**` row: pull request, merge request, issue, commit, compare and
//! release links, the branch, the worktree when there is no link, and the
//! SHAs the text names as commits. A reference the row already shows is not repeated, so the
//! row stays one short line. This module is pure: text in, value out.

/// The response-structure label of the row that names the work's own
/// references (`#selfcontainedresponse`).
pub const WORK_LABEL: &str = "**Work:**";

/// The most references of one kind a `**Work:**` row lists; the rest are
/// counted.
const MAX_LINKS: usize = 4;
const MAX_BRANCHES: usize = 2;
const MAX_COMMITS: usize = 4;

/// Path segments that make a URL a link to the work, not evidence about it.
const WORK_LINK_SEGMENTS: [&str; 5] = ["pull", "pulls", "merge_requests", "issues", "commit"];

/// Words that name what a SHA is, with the label it renders and its rank:
/// the work's own head first, its base last. `tree` names a tree object,
/// not a commit; a SHA that leads a list item ranks after every named one.
const COMMIT_LABELS: [(&str, &str, u8); 7] = [
    ("head", "head", 0),
    ("merge", "merge", 1),
    ("merged", "merge", 1),
    ("commit", "commit", 2),
    ("commits", "commit", 2),
    ("sha", "commit", 2),
    ("base", "base", 3),
];
const UNNAMED_COMMIT_RANK: u8 = 4;

#[derive(Debug, Default)]
struct WorkRefs {
    links: Vec<String>,
    branches: Vec<String>,
    worktrees: Vec<String>,
    /// `(rank, label, sha)`.
    commits: Vec<(u8, &'static str, String)>,
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// The work link `url` names, without its fragment or query, or `None` for a
/// URL that is evidence (a CI run, a comment's page section aside).
fn work_link(url: &str) -> Option<String> {
    let url = url.split(['#', '?']).next()?;
    let (scheme, rest) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    // `host/owner/repo/<kind>/<id>`, or deeper for a GitLab group path.
    for (at, segment) in segments.iter().enumerate().skip(1) {
        let Some(id) = segments.get(at + 1) else {
            break;
        };
        let keep = match *segment {
            "commit" => id.len() >= 7 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            kind if WORK_LINK_SEGMENTS.contains(&kind) => {
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
            }
            "compare" => !id.is_empty(),
            "tag" if at >= 2 && segments[at - 1] == "releases" => !id.is_empty(),
            _ => false,
        };
        if keep {
            return Some(format!("{scheme}://{}", segments[..=at + 1].join("/")));
        }
    }
    None
}

fn links_in(text: &str, refs: &mut WorkRefs) {
    let mut from = 0;
    while let Some(offset) = text[from..].find("http") {
        let start = from + offset;
        let end = text[start..]
            .find(|ch: char| ch.is_whitespace() || "<>()[]`\"'|".contains(ch))
            .map_or(text.len(), |at| start + at);
        let url = text[start..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '_']);
        if let Some(link) = work_link(url) {
            push_unique(&mut refs.links, link);
        }
        from = end.max(start + 4);
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'/')
}

/// The name after a `branch` / `worktree` word: a code span, or a bare token
/// with a `/` in it (`branch=fix/x`, `**Branch:** fix/x`).
fn named_after(rest: &str) -> Option<String> {
    let rest = rest.trim_start_matches([':', '*', '=', ' ']);
    let name = if let Some(span) = rest.strip_prefix('`') {
        span.split('`').next().filter(|_| span.contains('`'))?
    } else {
        let end = rest
            .find(|ch: char| ch.is_whitespace() || "`,;()[]<>\"'".contains(ch))
            .unwrap_or(rest.len());
        let bare = rest[..end].trim_end_matches(['.', ':']);
        if !bare.contains('/') {
            return None;
        }
        bare
    };
    let name = name.trim();
    let valid = !name.is_empty()
        && !name.contains(char::is_whitespace)
        && !name.contains("://")
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || "._/-+~".contains(ch));
    valid.then(|| name.to_string())
}

fn named_refs_in(text: &str, word: &str, into: &mut Vec<String>) {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(offset) = lower[from..].find(word) {
        let start = from + offset;
        let end = start + word.len();
        from = end;
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = bytes.get(end).is_none_or(|byte| !is_word_byte(*byte));
        if !(before_ok && after_ok) {
            continue;
        }
        if let Some(name) = named_after(&text[end..]) {
            push_unique(into, name);
        }
    }
}

/// The alphabetic word just before `at`, skipping the spaces and markup
/// between them, lowercased.
///
/// The word starts after the last non-alphabetic char, which may be
/// multi-byte (`→ 25b834b662`): step past that char's full UTF-8 width,
/// never one byte, or the slice lands inside it and panics.
fn word_before(text: &str, at: usize) -> String {
    let head = text[..at].trim_end_matches([' ', '`', ':', '*', '=', '(']);
    let start = head
        .char_indices()
        .rev()
        .find(|(_, ch)| !ch.is_ascii_alphabetic())
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    head[start..].to_ascii_lowercase()
}

fn commits_in(text: &str, refs: &mut WorkRefs) {
    let bytes = text.as_bytes();
    let mut at = 0;
    let mut last_end = 0;
    let mut last_label: Option<(&'static str, u8)> = None;
    while at < bytes.len() {
        if !bytes[at].is_ascii_alphanumeric() {
            at += 1;
            continue;
        }
        let start = at;
        while at < bytes.len() && bytes[at].is_ascii_alphanumeric() {
            at += 1;
        }
        let token = &text[start..at];
        if !(7..=40).contains(&token.len())
            || !token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            || !token.bytes().any(|b| b.is_ascii_digit())
            || !token.bytes().any(|b| b.is_ascii_lowercase())
        {
            continue;
        }
        // A response or queue id (`#r-…`), a path or URL segment, a UUID
        // part, or a file name is not a commit.
        let before = start.checked_sub(1).map(|index| bytes[index]);
        let after = bytes.get(at).copied();
        let after_next = bytes.get(at + 1).copied();
        if before.is_some_and(|b| matches!(b, b'-' | b'#' | b'/' | b'.' | b'@' | b'_'))
            || after.is_some_and(|b| matches!(b, b'-' | b'_' | b'/'))
            || (after == Some(b'.') && after_next.is_some_and(|b| b.is_ascii_alphanumeric()))
        {
            continue;
        }
        let word = word_before(text, start);
        if word == "tree" {
            continue;
        }
        // A hex run is a commit only when the text says so: a naming word
        // before it (`head`, `commit`, …), a list after one (`Commits: `a`,
        // `b``), or a list item it leads (`- `a1b2c3d` fix: …`). Other SHAs
        // are evidence (a checked base, a sibling repository's pin).
        let named = COMMIT_LABELS
            .iter()
            .find(|(have, _, _)| *have == word)
            .map(|(_, label, rank)| (*label, *rank));
        let between = &text[last_end.min(start)..start];
        let continues =
            !between.is_empty() && between.chars().all(|ch| matches!(ch, ' ' | '`' | ','));
        let Some((label, rank)) = named
            .or(last_label.filter(|_| continues))
            .or(leads_list_item(text, start).then_some(("commit", UNNAMED_COMMIT_RANK)))
        else {
            continue;
        };
        last_end = at;
        last_label = Some((label, rank));
        if !refs.commits.iter().any(|(_, _, sha)| sha == token) {
            refs.commits.push((rank, label, token.to_string()));
        }
    }
}

/// Whether the token at `start` is the first thing in its list item, a code
/// span aside.
fn leads_list_item(text: &str, start: usize) -> bool {
    let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let prefix = text[line_start..start].trim_start();
    let rest = if let Some(rest) = prefix
        .strip_prefix("- ")
        .or_else(|| prefix.strip_prefix("* "))
    {
        rest
    } else {
        let digits = prefix.bytes().take_while(u8::is_ascii_digit).count();
        match prefix[digits..]
            .strip_prefix(". ")
            .or_else(|| prefix[digits..].strip_prefix(") "))
        {
            Some(rest) if digits > 0 => rest,
            _ => return false,
        }
    };
    rest.trim_start_matches(['`', ' ']).is_empty()
}

fn extract(sources: &[&str]) -> WorkRefs {
    let mut refs = WorkRefs::default();
    for source in sources {
        links_in(source, &mut refs);
    }
    for source in sources {
        named_refs_in(source, "branch", &mut refs.branches);
        named_refs_in(source, "worktree", &mut refs.worktrees);
        commits_in(source, &mut refs);
    }
    // A SHA a work link already carries (a commit URL) is that link.
    let links = refs.links.clone();
    refs.commits
        .retain(|(_, _, sha)| !links.iter().any(|link| link.contains(sha.as_str())));
    refs.commits.sort_by_key(|(rank, _, _)| *rank);
    // A worktree path that is also a branch name is the branch.
    let branches = refs.branches.clone();
    refs.worktrees.retain(|path| !branches.contains(path));
    refs
}

/// The `**Work:**` value for the references in `sources` that `shown` (the
/// row's text so far) does not already carry, or `None` when there are none.
///
/// Links come first, then the branch, the worktree (only when there is no
/// link), and the commit SHAs, each labelled by the word before it (`head`,
/// `merge`, `base`, else `commit`) and listed head first, base and list-led
/// SHAs last. A SHA the text does not name as a commit is left out. A SHA counts as shown when its first
/// seven characters are, so a row that cites a short SHA does not repeat it.
pub fn work_value(sources: &[&str], shown: &str) -> Option<String> {
    let refs = extract(sources);
    let mut items = Vec::new();
    let mut more = 0;
    let mut take = |candidates: Vec<String>, limit: usize, items: &mut Vec<String>| {
        for (index, item) in candidates.into_iter().enumerate() {
            if index < limit {
                items.push(item);
            } else {
                more += 1;
            }
        }
    };
    let links: Vec<String> = refs
        .links
        .iter()
        .filter(|link| !shown.contains(link.as_str()))
        .cloned()
        .collect();
    take(links, MAX_LINKS, &mut items);
    let branches: Vec<String> = refs
        .branches
        .iter()
        .filter(|name| !shown.contains(name.as_str()))
        .map(|name| format!("branch `{name}`"))
        .collect();
    take(branches, MAX_BRANCHES, &mut items);
    if refs.links.is_empty() {
        let worktrees: Vec<String> = refs
            .worktrees
            .iter()
            .filter(|path| !shown.contains(path.as_str()))
            .map(|path| format!("worktree `{path}`"))
            .collect();
        take(worktrees, 1, &mut items);
    }
    let commits: Vec<String> = refs
        .commits
        .iter()
        .filter(|(_, _, sha)| !shown.contains(&sha[..7]))
        .map(|(_, label, sha)| format!("{label} `{sha}`"))
        .collect();
    take(commits, MAX_COMMITS, &mut items);
    if items.is_empty() {
        return None;
    }
    let mut value = items.join(", ");
    if more > 0 {
        value.push_str(&format!(" (+{more} more)"));
    }
    Some(value)
}

/// The `- **Work:** …` row for `sources`, indented by `indent`, ending in a
/// newline; empty when there is nothing to add or `shown` already has a
/// Work row.
pub fn work_row(indent: &str, sources: &[&str], shown: &str) -> String {
    if shown.contains(&format!("- {WORK_LABEL} ")) {
        return String::new();
    }
    work_value(sources, shown)
        .map(|value| format!("{indent}- {WORK_LABEL} {value}\n"))
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "response_work_refs_tests.rs"]
mod tests;
