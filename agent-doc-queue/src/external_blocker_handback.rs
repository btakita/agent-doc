//! `#externalblockerhandback`: a worker hand-back blocked on an outside
//! dependency.
//!
//! A subagent sometimes finds that its row cannot advance until something no
//! agent controls happens: another pull request merges, a coworker answers, a
//! vendor ships a fix. haiven-dev `tasks/sdk/sdk-dev.md` (2026-12-06) showed
//! the failure: the #448 worker's fix lived in PR #461, which a coworker would
//! merge the next day. The address gate rejected the hand-back because the fix
//! was not on #448's head, the row went back to `📥`, and closeout refused to
//! end with a pending subagent row undispatched. The coordinator could only
//! fail the row (terminal `❌`), keep a worker polling overnight, or leave the
//! row pending and be refused again.
//!
//! The worker now names the dependency on one line of its hand-back:
//!
//! ```text
//! BLOCKED-BEHIND #pr461 waiting on https://github.com/o/r/pull/461 to merge
//! ```
//!
//! `queue report-complete` then records the blocker where the queue already
//! reads blockers: a `(stays open: blocked behind #<id>; <reason>)` clause on
//! the row's tracked item ([`crate::queue_blocked`]). The row projects `⛔`,
//! drains and subagent dispatch skip it, closeout counts it as quiescent
//! `blocked`, and the claim is released. The row returns to `📥` on its own
//! when the clause changes, the operator disregards the edge, or the decision
//! graph settles the id (its linked pull request closes).
//!
//! A row that names an open tracked item (`do [#id]`, `[#id] ...`) gets the
//! clause on that item. A free-text row has no tracked item, so the plan adds
//! a backlog item `wait-<id>` that carries the clause and links the row to it
//! with a leading `[#wait-<id>]`, the same shape an operator writes by hand.
//!
//! An all-digit id (`#461`) is a pull request or issue number, which the
//! blocker derivation reads as a reference and never as a blocker, so it is
//! recorded as `#pr461`.
//!
//! This module is pure: document text in, document text out.

use agent_doc_element::{element, todo};
use agent_doc_element_backlog::backlog::{self, PendingItem, PendingListMarker, PendingState};
use agent_doc_element_queue::QueueItemIdentity;
use anyhow::{Context, Result, bail};

/// The line lead that names an outside dependency in a worker hand-back.
pub const BLOCKED_BEHIND_LEAD: &str = "BLOCKED-BEHIND";

/// Prefix of the backlog item created for a free-text row.
pub const WAIT_ITEM_PREFIX: &str = "wait-";

/// Longest reason, in characters, recorded in the clause.
const MAX_REASON_CHARS: usize = 400;

/// The outside dependency a hand-back names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalBlocker {
    /// Blocker id, lowercase, without `#`. Never all digits.
    pub id: String,
    /// One-line reason, sanitized so the clause stays balanced and cites no
    /// other id.
    pub reason: String,
}

impl ExternalBlocker {
    /// The stays-open clause recorded on the tracked item.
    pub fn clause(&self) -> String {
        format!("(stays open: blocked behind #{}; {})", self.id, self.reason)
    }
}

/// Parse the first `BLOCKED-BEHIND #<id> <reason>` line of `response`.
///
/// The line may carry a list marker or backticks. A separator (`:`, `;`,
/// `,`, or a dash) after the id is optional. Both the id and the reason are
/// required; a line missing either is ignored.
pub fn parse_external_blocker(response: &str) -> Option<ExternalBlocker> {
    response.lines().find_map(parse_line)
}

fn parse_line(line: &str) -> Option<ExternalBlocker> {
    let mut text = line.trim();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = text.strip_prefix(marker) {
            text = rest.trim_start();
            break;
        }
    }
    let text = text.trim_matches('`').trim();
    let rest = text.strip_prefix(BLOCKED_BEHIND_LEAD)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start().strip_prefix('#')?;
    let raw_id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let after_id = &rest[raw_id.len()..];
    let id = raw_id
        .replace('_', "-")
        .trim_matches('-')
        .to_ascii_lowercase();
    if id.is_empty() {
        return None;
    }
    let id = if id.chars().all(|c| c.is_ascii_digit()) {
        format!("pr{id}")
    } else {
        id
    };
    let reason = after_id
        .trim_start_matches('`')
        .trim_start()
        .trim_start_matches([':', ';', ',', '-', '\u{2013}', '\u{2014}'])
        .trim();
    let reason = sanitize_reason(reason);
    if reason.is_empty() {
        return None;
    }
    Some(ExternalBlocker { id, reason })
}

/// One line, balanced, and citing no `#id` of its own: a `#id` in the reason
/// would join the clause's cited ids and could turn the external clause into
/// a tracked one that a closed item never blocks. A `#` inside a URL fragment
/// (`pull/448#issuecomment-1`) follows an alphanumeric and is not an id.
fn sanitize_reason(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len());
    let mut previous: Option<char> = None;
    let mut chars = reason.chars().peekable();
    while let Some(ch) = chars.next() {
        let mapped = match ch {
            '(' => '[',
            ')' => ']',
            '\n' | '\r' | '\t' => ' ',
            '#' if !previous.is_some_and(char::is_alphanumeric)
                && chars
                    .peek()
                    .is_some_and(|next| next.is_ascii_alphanumeric()) =>
            {
                previous = Some(ch);
                continue;
            }
            other => other,
        };
        out.push(mapped);
        previous = Some(mapped);
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_REASON_CHARS).collect()
}

/// What [`plan_external_blocker`] changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalBlockerPlan {
    /// The successor document.
    pub content: String,
    /// The tracked item that carries the clause.
    pub tracked_id: String,
    /// True when the plan added the tracked item (a free-text row).
    pub created_item: bool,
    /// The relinked row's text before and after, for a free-text row.
    pub relinked_row: Option<(String, String)>,
}

/// Record `blocker` for the queue row whose claim identity is `identity`.
///
/// `item_text` is the claim's row text, used for the created backlog item's
/// description. The plan refuses when the row cannot be found, or when the
/// recorded clause would not block the row (for example, the id names an item
/// this document already closed).
pub fn plan_external_blocker(
    content: &str,
    identity: &QueueItemIdentity,
    item_text: &str,
    blocker: &ExternalBlocker,
) -> Result<ExternalBlockerPlan> {
    if let QueueItemIdentity::Id(id) = identity {
        let id = backlog::normalize_pending_id(id);
        if open_tracked_ids(content).contains(&id) {
            let updated = annotate_tracked_item(content, &id, blocker)?;
            ensure_blocked(&updated, &id, blocker)?;
            return Ok(ExternalBlockerPlan {
                content: updated,
                tracked_id: id,
                created_item: false,
                relinked_row: None,
            });
        }
    }
    let tracked_id = unique_wait_id(content, &blocker.id);
    let (relinked, old_row, new_row) = relink_row(content, identity, &tracked_id)?;
    let updated = append_backlog_item(&relinked, &tracked_id, item_text, blocker)?;
    ensure_blocked(&updated, &tracked_id, blocker)?;
    let blockers = crate::queue_blocked::QueueBlockers::from_content(&updated);
    anyhow::ensure!(
        blockers.blocks_row(&new_row),
        "the relinked row {new_row:?} does not resolve to tracked item #{tracked_id} \
         (#externalblockerhandback)"
    );
    Ok(ExternalBlockerPlan {
        content: updated,
        tracked_id,
        created_item: true,
        relinked_row: Some((old_row, new_row)),
    })
}

/// Open ids the blocker derivation reads clauses from: backlog-family and
/// review items, and open Todos.
fn open_tracked_ids(content: &str) -> std::collections::HashSet<String> {
    let mut open = std::collections::HashSet::new();
    let Ok(components) = element::parse(content) else {
        return open;
    };
    for comp in &components {
        if !(element::is_backlog_component(&comp.name) || element::is_review_component(&comp.name))
        {
            continue;
        }
        let (_, items, _) = backlog::parse_items(comp.content(content));
        open.extend(
            items
                .into_iter()
                .filter(|item| !item.is_done())
                .map(|item| backlog::normalize_pending_id(&item.id))
                .filter(|id| !id.is_empty()),
        );
    }
    let todos = todo::OwnedTodoIndex::from_components(content, &components);
    open.extend(
        todos
            .open_ids()
            .iter()
            .map(|id| backlog::normalize_pending_id(id))
            .filter(|id| !id.is_empty()),
    );
    open
}

/// Refuse a plan whose clause does not block `tracked_id`.
fn ensure_blocked(content: &str, tracked_id: &str, blocker: &ExternalBlocker) -> Result<()> {
    let blockers = crate::queue_blocked::QueueBlockers::from_content(content);
    let blocked_by = blockers.blockers_for_id(tracked_id).unwrap_or_default();
    anyhow::ensure!(
        blocked_by.iter().any(|id| id == &blocker.id),
        "recording `blocked behind #{}` does not block #{tracked_id}: #{} is already closed, \
         settled, or disregarded in this document. Name the dependency that is still open \
         (#externalblockerhandback)",
        blocker.id,
        blocker.id,
    );
    Ok(())
}

/// Append the clause to the first line of tracked item `id`. A clause that
/// already cites the blocker is left alone.
fn annotate_tracked_item(content: &str, id: &str, blocker: &ExternalBlocker) -> Result<String> {
    let components = element::parse(content).context("parse document components")?;
    for comp in &components {
        let tracked = element::is_backlog_component(&comp.name)
            || element::is_review_component(&comp.name)
            || todo::is_todo_component(&comp.name);
        if !tracked {
            continue;
        }
        let body = comp.content(content);
        let mut offset = comp.open_end;
        for line in body.split_inclusive('\n') {
            if line_is_open_item(line, id) {
                if crate::queue_blocked::stays_open_blocker_ids(line).contains(&blocker.id) {
                    return Ok(content.to_string());
                }
                let end = offset + line.trim_end().len();
                let mut updated = String::with_capacity(content.len() + blocker.reason.len() + 48);
                updated.push_str(&content[..end]);
                updated.push(' ');
                updated.push_str(&blocker.clause());
                updated.push_str(&content[end..]);
                return Ok(updated);
            }
            offset += line.len();
        }
    }
    bail!("tracked item #{id} has no open item line to record the blocker on")
}

/// True when `line` is the open item line `- [ ] [#id] ...` (any open
/// checkbox state, bullet or ordered marker).
fn line_is_open_item(line: &str, id: &str) -> bool {
    let trimmed = line.trim_start();
    let after_marker = if let Some(rest) = trimmed.strip_prefix("- ") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("* ") {
        rest
    } else {
        let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
        match trimmed[digits..].strip_prefix(". ") {
            Some(rest) if digits > 0 => rest,
            _ => return false,
        }
    };
    let Some(after_open) = after_marker.trim_start().strip_prefix('[') else {
        return false;
    };
    let Some((state, after_box)) = after_open.split_once(']') else {
        return false;
    };
    if state.eq_ignore_ascii_case("x") {
        return false;
    }
    let Some(rest) = after_box.trim_start().strip_prefix("[#") else {
        return false;
    };
    let Some((own, _)) = rest.split_once(']') else {
        return false;
    };
    backlog::normalize_pending_id(own) == id
}

/// `wait-<blocker>`, or `wait-<blocker>-<n>` when the document already gives
/// that id a meaning.
fn unique_wait_id(content: &str, blocker_id: &str) -> String {
    let reserved = backlog::document_reserved_identity_ids(content);
    let base = format!("{WAIT_ITEM_PREFIX}{blocker_id}");
    if !reserved.contains(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !reserved.contains(candidate))
        .expect("an unbounded candidate range always yields a free id")
}

/// Prefix the live queue row whose claim identity is `identity` with
/// `[#tracked_id] `. Returns the successor and the row's text before and after.
fn relink_row(
    content: &str,
    identity: &QueueItemIdentity,
    tracked_id: &str,
) -> Result<(String, String, String)> {
    let components = element::parse(content).context("parse document components")?;
    let mut hits = Vec::new();
    for comp in components.iter().filter(|comp| comp.name == "queue") {
        let body = comp.content(content);
        let Ok(spans) = crate::document_queue::parse_spans(body) else {
            continue;
        };
        let entries: Vec<_> = spans.iter().map(|(entry, _)| entry.clone()).collect();
        for (index, (entry, range)) in spans.iter().enumerate() {
            let crate::document_queue::QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if crate::queue_claim::claim_identity_at(&entries, index).as_ref() != Some(identity)
                && &crate::queue_claim::claim_identity(&prompt.text) != identity
            {
                continue;
            }
            hits.push((comp.open_end + range.start, prompt.text.clone()));
        }
    }
    let [(start, text)] = hits.as_slice() else {
        bail!(
            "found {} live queue rows for this claim; expected exactly one to link to the \
             blocked item (#externalblockerhandback)",
            hits.len()
        );
    };
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    let work_first_line = work.lines().next().unwrap_or_default().trim();
    anyhow::ensure!(
        !work_first_line.is_empty(),
        "the queue row has no work text to link"
    );
    let line_end = content[*start..]
        .find('\n')
        .map_or(content.len(), |offset| start + offset);
    let line = &content[*start..line_end];
    let at = line
        .find(work_first_line)
        .map(|offset| start + offset)
        .with_context(|| format!("locate the work text of queue row {text:?}"))?;
    let link = format!("[#{tracked_id}] ");
    let mut updated = String::with_capacity(content.len() + link.len());
    updated.push_str(&content[..at]);
    updated.push_str(&link);
    updated.push_str(&content[at..]);
    let prefix_len = text.len() - work.len();
    let new_text = format!("{}{link}{}", &text[..prefix_len], work);
    Ok((updated, text.clone(), new_text))
}

/// Append the created tracked item to the first `agent:backlog` component.
fn append_backlog_item(
    content: &str,
    tracked_id: &str,
    item_text: &str,
    blocker: &ExternalBlocker,
) -> Result<String> {
    let components = element::parse(content).context("parse document components")?;
    let Some(backlog_comp) = components
        .iter()
        .find(|comp| element::is_backlog_component(&comp.name))
    else {
        bail!(
            "the document has no agent:backlog component to record the blocked row in \
             (#externalblockerhandback)"
        );
    };
    let row = agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(item_text);
    let row = row.split_whitespace().collect::<Vec<_>>().join(" ");
    let row = shorten_github_links(&row.replace('`', "'"));
    let item = PendingItem {
        marker: PendingListMarker::Bullet,
        id: tracked_id.to_string(),
        state: PendingState::Open,
        gate_type: None,
        text: format!(
            "Run queue row `{row}` once its outside dependency resolves. {}",
            blocker.clause()
        ),
        continuation: String::new(),
    };
    let body = backlog::op_append_items(backlog_comp.content(content), &[item]);
    Ok(backlog_comp.replace_content(content, &body))
}

/// `https://github.com/<owner>/<repo>/pull/<n>` (or `/issues/<n>`) as
/// `<owner>/<repo>#<n>`.
///
/// The decision graph settles an external blocker when any GitHub link in
/// its item's text closes. The created item describes its row, and the row's
/// own pull request is the work, not the dependency, so the description keeps
/// the reference without the link. Only the reason links the dependency.
fn shorten_github_links(text: &str) -> String {
    const HOST: &str = "https://github.com/";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(HOST) {
        out.push_str(&rest[..at]);
        let after = &rest[at + HOST.len()..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>'))
            .unwrap_or(after.len());
        let path = &after[..end];
        let parts: Vec<&str> = path
            .trim_end_matches(['.', ',', ';', ':'])
            .split('/')
            .collect();
        match parts.as_slice() {
            [owner, repo, "pull" | "issues", number, ..]
                if !owner.is_empty()
                    && !repo.is_empty()
                    && !number.is_empty()
                    && number.chars().all(|c| c.is_ascii_digit()) =>
            {
                out.push_str(&format!("{owner}/{repo}#{number}"));
                let consumed = format!("{owner}/{repo}/{}/{number}", parts[2]);
                rest = &after[consumed.len().min(after.len())..];
                // Drop the rest of a deeper link (`/files`, `#discussion_r1`).
                let tail = rest
                    .find(|c: char| c.is_whitespace() || c == ':')
                    .unwrap_or(rest.len());
                if rest[..tail].starts_with(['/', '#']) {
                    rest = &rest[tail..];
                }
            }
            _ => {
                out.push_str(HOST);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocker() -> ExternalBlocker {
        parse_external_blocker(
            "Summary\nBLOCKED-BEHIND #461: waiting on https://github.com/o/r/pull/461 to merge\n",
        )
        .unwrap()
    }

    #[test]
    fn parses_the_line_and_records_a_pull_request_number_as_an_id() {
        let parsed = blocker();
        assert_eq!(parsed.id, "pr461");
        assert_eq!(
            parsed.reason,
            "waiting on https://github.com/o/r/pull/461 to merge"
        );
        assert_eq!(
            parsed.clause(),
            "(stays open: blocked behind #pr461; waiting on https://github.com/o/r/pull/461 to merge)"
        );
        let listed = parse_external_blocker(
            "- `BLOCKED-BEHIND #Vendor_Fix` \u{2014} the vendor (see PR #12) ships #pr9 next week\n",
        )
        .unwrap();
        assert_eq!(listed.id, "vendor-fix");
        assert_eq!(listed.reason, "the vendor [see PR 12] ships pr9 next week");
        let fragment =
            parse_external_blocker("BLOCKED-BEHIND #x https://h/pull/4#issuecomment-1").unwrap();
        assert_eq!(fragment.reason, "https://h/pull/4#issuecomment-1");
    }

    #[test]
    fn a_line_without_an_id_or_reason_is_not_a_blocker() {
        for text in [
            "BLOCKED-BEHIND #pr461",
            "BLOCKED-BEHIND pr461 waiting",
            "BLOCKED-BEHINDx #a b",
            "BLOCKED waiting on #a",
            "the worker said BLOCKED-BEHIND #a b",
        ] {
            assert!(parse_external_blocker(text).is_none(), "{text}");
        }
    }

    fn doc(queue: &str, backlog: &str) -> String {
        format!(
            "---\nagent_doc_format: template\n---\n\n\
             <!-- agent:run id=\"main\" subagents go -->\n{queue}<!-- /agent:run -->\n\n\
             <!-- agent:backlog -->\n{backlog}<!-- /agent:backlog -->\n"
        )
    }

    #[test]
    fn a_tracked_row_gets_the_clause_on_its_item() {
        let content = doc(
            "- do [#promote]\n",
            "- [ ] [#promote] Promote dev to main.\n- [ ] [#other] Other.\n",
        );
        let plan = plan_external_blocker(
            &content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &blocker(),
        )
        .unwrap();
        assert!(!plan.created_item);
        assert!(
            plan.content.contains(
                "- [ ] [#promote] Promote dev to main. (stays open: blocked behind #pr461; \
                 waiting on https://github.com/o/r/pull/461 to merge)\n- [ ] [#other] Other.\n"
            ),
            "{}",
            plan.content
        );
        let blockers = crate::queue_blocked::QueueBlockers::from_content(&plan.content);
        assert_eq!(
            blockers.blockers_for_row("do [#promote]"),
            Some(&["pr461".to_string()][..])
        );
        let again = plan_external_blocker(
            &plan.content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &blocker(),
        )
        .unwrap();
        assert_eq!(again.content, plan.content, "idempotent");
    }

    /// The sdk-dev.md shape: a nested `#address |> ...` leaf under a pull
    /// request heading, with no tracked item.
    #[test]
    fn a_free_text_row_is_linked_to_a_new_backlog_item() {
        let content = doc(
            "- ### https://github.com/o/r/pull/448\n  \
             - \u{1f6a7} [#subagent:pr448-wait#2] #address |> #adversarial | #pr-ready\n\
             - do [#other]\n",
            "- [ ] [#other] Other.\n",
        );
        let entries = crate::document_queue::parse(
            element::parse(&content)
                .unwrap()
                .iter()
                .find(|comp| comp.name == "queue")
                .unwrap()
                .content(&content),
        )
        .unwrap();
        let identity = crate::queue_claim::claim_identity_at(&entries, 1).unwrap();
        let item_text = crate::document_queue::lineage_claim_text(&entries, 1).unwrap();
        let plan = plan_external_blocker(&content, &identity, &item_text, &blocker()).unwrap();
        assert!(plan.created_item);
        assert_eq!(plan.tracked_id, "wait-pr461");
        assert!(
            plan.content.contains(
                "  - \u{1f6a7} [#subagent:pr448-wait#2] [#wait-pr461] #address |> #adversarial | #pr-ready\n"
            ),
            "{}",
            plan.content
        );
        assert!(
            plan.content.contains(
                "- [ ] [#wait-pr461] Run queue row `o/r#448: #address |> \
                 #adversarial | #pr-ready` once its outside dependency resolves. (stays open: \
                 blocked behind #pr461; waiting on https://github.com/o/r/pull/461 to merge)\n"
            ),
            "{}",
            plan.content
        );
        let blockers = crate::queue_blocked::QueueBlockers::from_content(&plan.content);
        assert!(blockers.blocks_row("[#wait-pr461] #address |> #adversarial | #pr-ready"));
        assert!(!blockers.blocks_row("do [#other]"));
        let second = plan_external_blocker(
            &content.replace(
                "- [ ] [#other] Other.\n",
                "- [ ] [#other] Other.\n- [x] [#wait-pr461] Earlier wait.\n",
            ),
            &identity,
            &item_text,
            &blocker(),
        )
        .unwrap();
        assert_eq!(second.tracked_id, "wait-pr461-2");
    }

    #[test]
    fn row_links_are_shortened_so_only_the_reason_links_the_dependency() {
        assert_eq!(
            shorten_github_links(
                "https://github.com/o/r/pull/448: #address and https://github.com/o/r/pull/9/files x \
                 https://github.com/o/r/issues/3. https://github.com/o/r"
            ),
            "o/r#448: #address and o/r#9 x o/r#3. https://github.com/o/r"
        );
    }

    #[test]
    fn a_blocker_this_document_already_closed_is_refused() {
        let content = doc(
            "- do [#promote]\n",
            "- [ ] [#promote] Promote.\n- [x] [#pr461] Merged.\n",
        );
        let err = plan_external_blocker(
            &content,
            &QueueItemIdentity::Id("promote".into()),
            "do [#promote]",
            &blocker(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not block #promote"), "{err}");
    }
}
