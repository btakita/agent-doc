//! Pure inbound queue-head composition and dedupe (`#queueinbound`, GH #237).
//!
//! `agent-doc queue add <FILE> --source <name> [--key <k>] [--attach <PATH>] <TEXT>`
//! lets an external tool (an editor plugin, a play-mode bridge, a CI watcher)
//! hand work to a session. This module owns the deterministic half: the
//! attributed head shape, its validation, the dedupe rule, and the queue-body
//! insertion. The IO crate owns redaction, attachment storage, and the
//! binary-owned write.
//!
//! Head shape (one queue line, always single-line):
//!
//! ```text
//! - [from:<source>] <text>
//! - [from:<source> key=<key>] <text> (attachment: <path>)
//! ```
//!
//! The `[from:...]` tag carries no `#`, so it never reads as a tracked-work id
//! or a preset reference; the head classifies as an ordinary drainable
//! free-text head. Dedupe is visible in the document itself (no side ledger):
//! a LIVE (unstruck) queue head with the same `source` + `key` makes the add a
//! no-op. Without `--key`, a live head with byte-identical rendered text is the
//! duplicate. A struck (consumed) head never blocks a later add, so a recurring
//! failure re-enters the queue once its earlier head was handled.

use anyhow::{Result, bail};

use crate::document_queue::{self, QueueEntry};

/// Prefix of the attribution tag every inbound head starts with.
pub const INBOUND_TAG_PREFIX: &str = "[from:";

/// Parsed `[from:<source> key=<key>]` attribution of a queue head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundTag {
    pub source: String,
    pub key: Option<String>,
}

/// Outcome of planning an inbound append against the current document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundAppendPlan {
    /// The head is new; `content` is the full document with it appended.
    Append { content: String, head: String },
    /// A live head already carries this key (or identical text): no write.
    Duplicate { existing: String },
}

/// Where [`plan_queue_followups_targeted`] put the follow-ups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueFollowupPlan {
    pub content: String,
    /// The queue that received the heads.
    pub queue_id: String,
    /// `Some(loop_id)` when the origin's queue was an `agent:loop` and the
    /// heads were redirected to `queue_id` (`#loopnoinsert`).
    pub redirected_from_loop: Option<String>,
    /// `#consolidateasks`: incoming rows that updated a live `🙋` ask instead
    /// of being appended.
    pub consolidated: Vec<String>,
}

/// Insert queue-local follow-up heads inside the origin row's own prompt tree,
/// at that row's nesting depth, after that row's own children. A nested origin
/// does not hoist its follow-ups to a column-0 sibling, except out of a
/// standalone action row it is nested under (`#parentstrike`,
/// [`crate::followup_lift::hoisted_followup_slot`]). Queue id and origin
/// are both mandatory: a mirrored copy in another queue must never redirect
/// the insertion to the document's selected queue.
pub fn plan_queue_followups(
    content: &str,
    queue_id: &str,
    origin: &str,
    followups: &[String],
) -> Result<String> {
    Ok(plan_queue_followups_targeted(content, queue_id, origin, followups)?.content)
}

/// [`plan_queue_followups`], reporting the queue that received the heads.
///
/// `#loopnoinsert`: when `queue_id` names an `agent:loop`, the follow-ups are
/// one-off work, not recurring loop rows (a loop pass would restore them every
/// pass). They go to the document's [`crate::queue_graph::insertion_component`]
/// `agent:run` instead: right after the origin's mirrored copy there when one
/// is live, else at the end of that queue. A document with only loops refuses.
pub fn plan_queue_followups_targeted(
    content: &str,
    queue_id: &str,
    origin: &str,
    followups: &[String],
) -> Result<QueueFollowupPlan> {
    if followups.is_empty() {
        bail!("queue follow-up needs at least one --item");
    }
    let (target_id, redirected) = followup_target_queue(content, queue_id)?;
    // `#consolidateasks`: fold a repeated operator ask into the live row
    // before appending anything else, so a re-review at a new head updates
    // that row instead of stacking another `🙋` line.
    let consolidated =
        crate::ask_consolidation::consolidate_operator_asks(content, &target_id, origin, followups);
    let absorbed = consolidated.absorbed.clone();
    let remaining: Vec<String> = followups
        .iter()
        .filter(|row| !absorbed.iter().any(|kept| kept == *row))
        .cloned()
        .collect();
    let origin = consolidated.origin_text.as_deref().unwrap_or(origin);
    if remaining.is_empty() {
        return Ok(QueueFollowupPlan {
            content: consolidated.content,
            queue_id: target_id,
            redirected_from_loop: redirected,
            consolidated: absorbed,
        });
    }
    let mut plan = insert_queue_followups(&consolidated.content, queue_id, origin, &remaining)?;
    plan.consolidated = absorbed;
    Ok(plan)
}

/// The queue that receives follow-ups, and the loop id when they were
/// redirected out of an `agent:loop` (`#loopnoinsert`).
fn followup_target_queue(content: &str, queue_id: &str) -> Result<(String, Option<String>)> {
    let components = agent_doc_element::element::parse(content)?;
    let named = crate::queue_graph::component_for_id(content, &components, queue_id)?
        .ok_or_else(|| anyhow::anyhow!("agent:queue id `{queue_id}` not found"))?;
    if crate::queue_graph::is_loop_queue(named) {
        let target_id = crate::queue_graph::insertion_queue_id(content, &components)?.ok_or_else(
            || {
                anyhow::anyhow!(
                    "queue follow-up origin is in `agent:loop` id `{queue_id}`, and the document has no `agent:run` to receive the follow-ups; add `<!-- agent:run -->` ... `<!-- /agent:run -->` (follow-ups never join a loop)"
                )
            },
        )?;
        Ok((target_id, Some(queue_id.to_string())))
    } else {
        Ok((queue_id.to_string(), None))
    }
}

fn insert_queue_followups(
    content: &str,
    queue_id: &str,
    origin: &str,
    followups: &[String],
) -> Result<QueueFollowupPlan> {
    if followups.is_empty() {
        bail!("queue follow-up needs at least one --item");
    }
    let components = agent_doc_element::element::parse(content)?;
    let named = crate::queue_graph::component_for_id(content, &components, queue_id)?
        .ok_or_else(|| anyhow::anyhow!("agent:queue id `{queue_id}` not found"))?;
    if crate::queue_graph::is_loop_queue(named) {
        let target_id = crate::queue_graph::insertion_queue_id(content, &components)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "queue follow-up origin is in `agent:loop` id `{queue_id}`, and the document has no `agent:run` to receive the follow-ups; add `<!-- agent:run -->` ... `<!-- /agent:run -->` (follow-ups never join a loop)"
                )
            })?;
        let target = crate::queue_graph::component_for_id(content, &components, &target_id)?
            .ok_or_else(|| anyhow::anyhow!("agent:queue id `{target_id}` not found"))?;
        let slots = live_origin_subtree_ends(target.content(content), origin);
        let (insertion_at, indent_prefix) = match slots.as_slice() {
            [slot] => (target.open_end + slot.end, slot.prefix.clone()),
            _ => {
                let body = target.content(content);
                if body.is_empty() || body.ends_with('\n') {
                    (target.close_start, String::new())
                } else {
                    // Keep the closing marker on its own line.
                    return Ok(QueueFollowupPlan {
                        content: splice_followups(
                            content,
                            target.close_start,
                            "\n",
                            "",
                            followups,
                        )?,
                        queue_id: target_id,
                        redirected_from_loop: Some(queue_id.to_string()),
                        consolidated: Vec::new(),
                    });
                }
            }
        };
        return Ok(QueueFollowupPlan {
            content: splice_followups(content, insertion_at, "", &indent_prefix, followups)?,
            queue_id: target_id,
            redirected_from_loop: Some(queue_id.to_string()),
            consolidated: Vec::new(),
        });
    }
    let queue = named;
    let matches = live_origin_subtree_ends(queue.content(content), origin);
    let slot = match matches.as_slice() {
        [slot] => slot,
        [] => bail!("queue follow-up origin {origin:?} not found in queue id `{queue_id}`"),
        _ => bail!("queue follow-up origin {origin:?} is ambiguous in queue id `{queue_id}`"),
    };
    // `#prgroup` / `#subjectgroup`: a follow-up row goes under the head it
    // belongs to (a pull request or a subject), or under a subject head this
    // write creates for its token; every other row keeps the origin's slot.
    // Slots are offsets into the same body, so the later one is written
    // first.
    let mut groups: Vec<FollowupGroup> = Vec::new();
    for item in followups {
        let placed = slot.line.and_then(|line| {
            crate::followup_group::grouped_followup_slot(queue.content(content), line, item)
        });
        let (end, prefix, new_head) = match placed {
            Some(crate::followup_group::GroupedSlot::Under { at, prefix }) => (at, prefix, None),
            Some(crate::followup_group::GroupedSlot::CreateSubject { at, slug, title }) => {
                (at, String::new(), Some((slug, title)))
            }
            None => (slot.end, slot.prefix.clone(), None),
        };
        // Rows of one call naming one new slug share its one head.
        let found = groups
            .iter_mut()
            .find(|group| match (&group.new_head, &new_head) {
                (Some((held, _)), Some((slug, _))) => held == slug,
                (None, None) => group.end == end && group.prefix == prefix,
                _ => false,
            });
        match found {
            Some(group) => group.items.push(item.clone()),
            None => groups.push(FollowupGroup {
                order: groups.len(),
                end,
                prefix,
                new_head,
                items: vec![item.clone()],
            }),
        }
    }
    // Each splice at one offset lands before the earlier ones. A subject's
    // last-child slot, a nested pull-request head's and the end of the
    // origin's column-0 tree can be one offset, so created heads are written
    // first (in reverse, so they read in item order and below everything
    // else at that offset), then the shallower rows, so the deeper rows stay
    // above them, inside their head.
    groups.sort_by_key(|group| {
        (
            std::cmp::Reverse(group.end),
            group.new_head.is_none(),
            group.prefix.len(),
            std::cmp::Reverse(group.order),
        )
    });
    let mut updated = content.to_string();
    for group in &groups {
        let at = queue.open_end + group.end;
        // A slot at the end of a body with no final newline starts a line.
        let mut lead = if at > 0 && !updated[..at].ends_with('\n') {
            "\n".to_string()
        } else {
            String::new()
        };
        let prefix = match &group.new_head {
            Some((slug, title)) => {
                lead.push_str(&crate::followup_group::created_subject_head(
                    slug,
                    title.as_deref(),
                ));
                lead.push('\n');
                "  "
            }
            None => group.prefix.as_str(),
        };
        updated = splice_followups(&updated, at, &lead, prefix, &group.items)?;
    }
    Ok(QueueFollowupPlan {
        content: updated,
        queue_id: queue_id.to_string(),
        redirected_from_loop: None,
        consolidated: Vec::new(),
    })
}

/// Follow-up rows of one call that share one slot.
struct FollowupGroup {
    /// Position among the call's groups, in item order.
    order: usize,
    /// Body-relative insertion offset.
    end: usize,
    /// Line prefix of each row.
    prefix: String,
    /// `#subjectgroup` option B: the slug and title of the subject head this
    /// write creates at `end`, with the rows nested under it.
    new_head: Option<(String, Option<String>)>,
    items: Vec<String>,
}

fn splice_followups(
    content: &str,
    insertion_at: usize,
    lead: &str,
    indent_prefix: &str,
    followups: &[String],
) -> Result<String> {
    let mut insertion = String::from(lead);
    for item in followups {
        let item = normalize_inbound_text(item)?;
        insertion.push_str(indent_prefix);
        insertion.push_str("- ");
        insertion.push_str(&item);
        insertion.push('\n');
    }
    let mut updated = String::with_capacity(content.len() + insertion.len());
    updated.push_str(&content[..insertion_at]);
    updated.push_str(&insertion);
    updated.push_str(&content[insertion_at..]);
    Ok(updated)
}

/// Where one follow-up block is written: after the origin row's own children,
/// repeating that row's leading whitespace so the new rows stay in its tree.
struct FollowupSlot {
    end: usize,
    prefix: String,
    /// Line index of the origin row in the body, while the slot is still the
    /// origin's own (`None` once `#parentstrike` hoisted it).
    line: Option<usize>,
}

/// Body-relative insertion slots of every live (unstruck) row whose head text
/// is `origin`.
///
/// The slot is the end of that row's own descendant subtree, at that row's
/// nesting depth. A follow-up is not hoisted to the column-0 ancestor: the
/// prompt tree that produced it keeps the new row. Inserting at a shallower
/// indent would make the origin's later siblings look like children of the
/// follow-up (`#queueprojectiondrift`). An ATX heading still ends the list, so
/// the slot never crosses one. A Waiting-on-you packet does not read the row
/// as the operator's answer; that classification lives in
/// [`crate::waiting_packet`], not by leaving the tree.
///
/// `#followuporiginmarkers`: a top-level row is often a `### ` navigation
/// heading, and its lifecycle projection (`☑️`/`🚧`, `[#subagent:x#N]`,
/// `⟦published⟧`) changes while the worker runs. Both sides compare as work
/// text ([`origin_match_text`]), so the decorated text `queue report-complete`
/// reads back from the row and the plain `do [#id]` an operator types both
/// find it. When no row matches that text exactly, an id-backed origin
/// (`[#id]`, `do [#id]`) matches the one live row carrying the same tracked
/// id; several such rows stay ambiguous and fail closed.
fn live_origin_subtree_ends(body: &str, origin: &str) -> Vec<FollowupSlot> {
    let wanted = origin_match_text(origin);
    let exact = origin_subtree_ends(body, |row| row == wanted);
    if !exact.is_empty() {
        return exact;
    }
    match agent_doc_element_queue::queue_head_identity(&wanted) {
        agent_doc_element_queue::QueueItemIdentity::Id(id) => origin_subtree_ends(body, |row| {
            matches!(
                agent_doc_element_queue::queue_head_identity(row),
                agent_doc_element_queue::QueueItemIdentity::Id(row_id)
                    if row_id.eq_ignore_ascii_case(&id)
            )
        }),
        agent_doc_element_queue::QueueItemIdentity::FreeText(_) => exact,
    }
}

/// A row's (or an origin's) comparable work text: the `### ` navigation
/// heading and the lifecycle projection removed.
fn origin_match_text(text: &str) -> String {
    crate::queue_head_alignment::normalize_queue_head_text(
        crate::document_queue::strip_top_level_queue_heading(text),
    )
}

/// [`live_origin_subtree_ends`] for every live row whose work text satisfies
/// `matches`.
fn origin_subtree_ends(body: &str, matches_row: impl Fn(&str) -> bool) -> Vec<FollowupSlot> {
    let lines = body
        .split_inclusive('\n')
        .scan(0usize, |offset, line| {
            *offset += line.len();
            Some((*offset, line))
        })
        .collect::<Vec<_>>();
    let line_texts: Vec<&str> = lines
        .iter()
        .map(|(_, line)| line.trim_end_matches(['\r', '\n']))
        .collect();
    // A `- ` line pasted inside a closed `---` / `~~~` prompt fence is that
    // prompt's text, not its own origin. The fence itself is the origin
    // (`non_list_prompt_origin_slots`).
    let fence_interiors = document_queue::closed_queue_fence_line_ranges(&line_texts);
    let inside_fence = |index: usize| {
        fence_interiors
            .iter()
            .any(|&(open, close)| index > open && index < close)
    };
    let mut matches = Vec::new();
    for (index, (line_end, line)) in lines.iter().enumerate() {
        if inside_fence(index) {
            continue;
        }
        let line_text = line.trim_end_matches(['\r', '\n']);
        let indent = line_indent(line_text);
        // `#orderedsteps`: a numbered step is an origin too.
        let dedented = line_text.trim_start();
        let ordered = agent_doc_element_queue::ordered_list_marker_len(dedented);
        let Some(prompt) = dedented
            .strip_prefix("- ")
            .or_else(|| ordered.map(|len| &dedented[len + 1..]))
            .filter(|text| !text.trim_start().starts_with("~~"))
        else {
            continue;
        };
        // A struck row (`### ~~text~~`, `~### text~`) is closed work.
        let unheaded = crate::document_queue::strip_top_level_queue_heading(prompt);
        if crate::document_queue::parse_completed_inline(unheaded).is_some() {
            continue;
        }
        if !matches_row(&origin_match_text(prompt)) {
            continue;
        }
        let mut subtree_end = *line_end;
        for (descendant_end, descendant) in lines.iter().skip(index + 1) {
            let descendant = descendant.trim_end_matches(['\r', '\n']);
            if descendant.trim().is_empty() {
                continue;
            }
            // An ATX heading interrupts the list. The follow-up stays on this
            // side of it, still inside the origin's tree.
            if is_atx_heading(descendant) && line_indent(descendant) <= indent {
                break;
            }
            let descendant_indent = line_indent(descendant);
            if is_dash_or_ordered_item(descendant) {
                if descendant_indent <= indent {
                    break;
                }
                subtree_end = *descendant_end;
                continue;
            }
            if descendant_indent > indent {
                subtree_end = *descendant_end;
                continue;
            }
            break;
        }
        let prefix_len = line_text.len() - line_text.trim_start_matches([' ', '\t']).len();
        // `#orderedsteps`: a numbered step's follow-ups nest under it, at the
        // step's content column, so they belong to the step instead of
        // becoming unnumbered siblings that would run beside the sequence.
        let prefix = match ordered {
            Some(len) => format!("{}{}", &line_text[..prefix_len], " ".repeat(len + 1)),
            None => line_text[..prefix_len].to_string(),
        };
        // `#parentstrike`: an origin nested directly under a standalone
        // action row (a follow-up or `[operator-verify]` row, never a group
        // label) gives its follow-ups to that row's level, after its subtree.
        // Inside it they would turn the action row into a group parent that
        // no agent path closes.
        let hoisted = crate::followup_lift::hoisted_followup_slot(body, index);
        let line = hoisted.is_none().then_some(index);
        let (subtree_end, prefix) = hoisted.unwrap_or((subtree_end, prefix));
        matches.push(FollowupSlot {
            end: subtree_end,
            prefix,
            line,
        });
    }
    // `#lineageack`: a reported head rendered as a bullet-less `---` / `~~~`
    // fence (or a one-line bare checkbox) is not a list row. `queue
    // report-complete` names it by its checkbox line. The slot is the byte
    // after the closer, at column 0, so the inserted row is outside the fence.
    matches.extend(non_list_prompt_origin_slots(body, &matches_row));
    matches
}

/// Insertion slots for live prompts whose source is not a list item.
fn non_list_prompt_origin_slots(
    body: &str,
    matches_row: &impl Fn(&str) -> bool,
) -> Vec<FollowupSlot> {
    let Ok(spans) = document_queue::parse_spans(body) else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for (entry, range) in spans {
        let document_queue::QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        let source = body.get(range.clone()).unwrap_or("");
        let first_source = source.lines().next().unwrap_or("");
        if document_queue::split_list_item(first_source).is_some()
            || first_source
                .trim_start()
                .strip_prefix('`')
                .is_some_and(|rest| document_queue::split_list_item(rest).is_some())
        {
            continue;
        }
        let first_work = prompt
            .text
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or(prompt.text.as_str());
        if !matches_row(&origin_match_text(&prompt.text))
            && !matches_row(&origin_match_text(first_work))
        {
            continue;
        }
        matches.push(FollowupSlot {
            end: range.end,
            prefix: String::new(),
            line: None,
        });
    }
    matches
}

fn line_indent(text: &str) -> usize {
    text.len() - text.trim_start().len()
}

fn is_dash_or_ordered_item(text: &str) -> bool {
    let rest = text.trim_start_matches([' ', '\t']);
    if rest.starts_with("- ") {
        return true;
    }
    agent_doc_element_queue::ordered_list_marker_len(rest).is_some()
}

/// CommonMark ATX heading: one to six `#` at column 0–3, then a space or end.
fn is_atx_heading(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && index < 3 && bytes[index] == b' ' {
        index += 1;
    }
    let hashes = bytes[index..]
        .iter()
        .take_while(|byte| **byte == b'#')
        .count();
    if !(1..=6).contains(&hashes) {
        return false;
    }
    match bytes.get(index + hashes) {
        None => true,
        Some(b' ' | b'\t') => true,
        Some(_) => false,
    }
}

fn valid_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':' | '/' | '@')
}

/// Validate a `--source` / `--key` token. Tokens are restricted so the tag
/// round-trips through [`parse_inbound_tag`] and can never smuggle a `#id`,
/// a bracket, or whitespace into the queue line.
pub fn validate_inbound_token(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("--{label} must not be empty");
    }
    if value.len() > 128 {
        bail!("--{label} must be at most 128 characters");
    }
    if let Some(bad) = value.chars().find(|ch| !valid_token_char(*ch)) {
        bail!(
            "--{label} {value:?} contains {bad:?}; allowed characters are ASCII letters, digits, and - _ . : / @"
        );
    }
    Ok(())
}

/// Collapse `text` to one queue line: every whitespace run (including
/// newlines) becomes a single space. Empty text is refused.
pub fn normalize_inbound_text(text: &str) -> Result<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        bail!("queue add: the head text must not be empty");
    }
    Ok(collapsed)
}

/// Render the attributed queue-head text (without the `- ` list marker).
/// `text` must already be normalized and redacted; `attachments` are the
/// project-relative paths of already-redacted attachment copies.
pub fn render_inbound_head(
    source: &str,
    key: Option<&str>,
    text: &str,
    attachments: &[String],
) -> String {
    let mut head = String::from(INBOUND_TAG_PREFIX);
    head.push_str(source);
    if let Some(key) = key {
        head.push_str(" key=");
        head.push_str(key);
    }
    head.push_str("] ");
    head.push_str(text);
    for attachment in attachments {
        head.push_str(" (attachment: ");
        head.push_str(attachment);
        head.push(')');
    }
    head
}

/// Parse the leading `[from:<source>( key=<key>)?]` tag of a queue head.
pub fn parse_inbound_tag(head: &str) -> Option<InboundTag> {
    let rest = head.trim_start().strip_prefix(INBOUND_TAG_PREFIX)?;
    let close = rest.find(']')?;
    let inner = &rest[..close];
    let (source, key) = match inner.split_once(" key=") {
        Some((source, key)) => (source, Some(key)),
        None => (inner, None),
    };
    if source.is_empty() || !source.chars().all(valid_token_char) {
        return None;
    }
    if let Some(key) = key
        && (key.is_empty() || !key.chars().all(valid_token_char))
    {
        return None;
    }
    Some(InboundTag {
        source: source.to_string(),
        key: key.map(str::to_string),
    })
}

/// Live (unstruck) queue prompt texts of a queue body.
fn live_queue_prompts(body: &str) -> Result<Vec<String>> {
    Ok(document_queue::parse(body)?
        .into_iter()
        .filter_map(|entry| match entry {
            QueueEntry::Prompt(prompt) => Some(prompt.text.trim().to_string()),
            _ => None,
        })
        .collect())
}

/// Plan appending `head` (rendered by [`render_inbound_head`]) to the end of
/// the document's selected `agent:run` component (the first one unless a
/// queue set selects another).
///
/// The insertion is byte-preserving: every existing queue line, including
/// operator formatting the queue parser would normalize, stays exactly as
/// authored (`#qauthorder`); only the new `- <head>` line is added before the
/// closing marker.
pub fn plan_inbound_append(
    content: &str,
    head: &str,
    source: &str,
    key: Option<&str>,
) -> Result<InboundAppendPlan> {
    let components = agent_doc_element::element::parse(content)?;
    // The selected queue block preflight reads (`queue_graph`) when it is an
    // `agent:run`, so the head lands where the next preflight looks for queue
    // work. A selected `agent:loop` is never the target (`#loopnoinsert`): the
    // head goes to the first `agent:run` instead.
    let Some(queue) = crate::queue_graph::insertion_component(content, &components)? else {
        bail!(
            "no agent:run component found. Add `<!-- agent:run -->` ... `<!-- /agent:run -->` to the document; items are never added to an `agent:loop`. (`agent:queue` remains a supported compatibility alias.)"
        );
    };
    let body = &content[queue.open_end..queue.close_start];
    for live in live_queue_prompts(body)? {
        let duplicate = match key {
            Some(key) => parse_inbound_tag(&live)
                .is_some_and(|tag| tag.source == source && tag.key.as_deref() == Some(key)),
            None => live == head,
        };
        if duplicate {
            return Ok(InboundAppendPlan::Duplicate { existing: live });
        }
    }
    let mut insertion = String::new();
    if !body.is_empty() && !body.ends_with('\n') {
        insertion.push('\n');
    }
    insertion.push_str("- ");
    insertion.push_str(head);
    insertion.push('\n');
    let mut updated = String::with_capacity(content.len() + insertion.len());
    updated.push_str(&content[..queue.close_start]);
    updated.push_str(&insertion);
    updated.push_str(&content[queue.close_start..]);
    Ok(InboundAppendPlan::Append {
        content: updated,
        head: head.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = concat!(
        "---\nqueue_active: true\n---\n\n",
        "<!-- agent:queue go -->\n",
        "- current task\n",
        "- ~~done earlier~~\n",
        "<!-- /agent:queue -->\n",
    );

    #[test]
    fn renders_and_parses_attribution_round_trip() {
        let head = render_inbound_head(
            "unity",
            Some("test/PlayerSpec"),
            "PlayerSpec failed",
            &[".agent-doc/inbound/abc-log.txt".to_string()],
        );
        assert_eq!(
            head,
            "[from:unity key=test/PlayerSpec] PlayerSpec failed (attachment: .agent-doc/inbound/abc-log.txt)"
        );
        assert_eq!(
            parse_inbound_tag(&head),
            Some(InboundTag {
                source: "unity".into(),
                key: Some("test/PlayerSpec".into()),
            })
        );
        assert_eq!(
            parse_inbound_tag("[from:ci] build broke").unwrap().key,
            None
        );
        assert_eq!(parse_inbound_tag("plain operator prompt"), None);
    }

    #[test]
    fn tokens_reject_hash_brackets_and_whitespace() {
        assert!(validate_inbound_token("source", "ci-watcher").is_ok());
        for bad in ["", "a b", "x#y", "x]y", "[x"] {
            assert!(validate_inbound_token("source", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn text_collapses_to_one_line() {
        assert_eq!(
            normalize_inbound_text("  line one\n  line two\t end ").unwrap(),
            "line one line two end"
        );
        assert!(normalize_inbound_text(" \n ").is_err());
    }

    #[test]
    fn append_lands_before_close_marker_byte_preserving() {
        let head = render_inbound_head("ci", None, "fix the build", &[]);
        let InboundAppendPlan::Append { content, .. } =
            plan_inbound_append(DOC, &head, "ci", None).unwrap()
        else {
            panic!("expected append");
        };
        assert_eq!(
            content,
            DOC.replace(
                "- ~~done earlier~~\n",
                "- ~~done earlier~~\n- [from:ci] fix the build\n"
            )
        );
    }

    #[test]
    fn followups_from_a_loop_origin_land_after_its_run_copy_never_in_the_loop() {
        // `#loopnoinsert`: the worker ran `do [#httpsgithubcom]` from the
        // `issues` loop. Its one-off follow-ups belong in `agent:run`, right
        // after the mirrored copy there; the loop stays byte-identical so no
        // later pass restores them as recurring rows.
        let doc = concat!(
            "<!-- agent:queue id=main subagents -->\n",
            "- do [#httpsgithubcom]\n",
            "- other work\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:queue id=issues loop interval=1h -->\n",
            "- do [#httpsgithubcom]\n",
            "- existing tail\n",
            "<!-- /agent:queue -->\n",
        );
        let followups = vec![
            "#gh-fix https://github.com/btakita/agent-doc/issues/303".to_string(),
            "release + publish".to_string(),
        ];
        let plan = plan_queue_followups_targeted(doc, "issues", "do [#httpsgithubcom]", &followups)
            .unwrap();
        assert_eq!(plan.queue_id, "main");
        assert_eq!(plan.redirected_from_loop.as_deref(), Some("issues"));
        assert_eq!(
            plan.content,
            concat!(
                "<!-- agent:queue id=main subagents -->\n",
                "- do [#httpsgithubcom]\n",
                "- #gh-fix https://github.com/btakita/agent-doc/issues/303\n",
                "- release + publish\n",
                "- other work\n",
                "<!-- /agent:queue -->\n\n",
                "<!-- agent:queue id=issues loop interval=1h -->\n",
                "- do [#httpsgithubcom]\n",
                "- existing tail\n",
                "<!-- /agent:queue -->\n",
            )
        );
    }

    /// A nested origin keeps its follow-ups in its own prompt tree, at its
    /// indent, after its own children. They are not hoisted to a column-0
    /// sibling of the parent, and the parent's other child stays put.
    #[test]
    fn followups_of_a_nested_origin_land_after_its_top_level_row() {
        let doc = concat!(
            "<!-- agent:queue id=main -->\n",
            "- do [#parent]\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **Choices:**\n",
            "      - **Leave them out**: apply nothing\n",
            "        - ☑️ [#subagent:worker#1] pick: leave them out\n",
            "  - 🙋☑️ [#subagent:parent#1] Resolve the open operator action.\n",
            "- later work\n",
            "<!-- /agent:queue -->\n",
        );
        let updated = plan_queue_followups(
            doc,
            "main",
            "☑️ [#subagent:worker#1] pick: leave them out",
            &["first".to_string(), "second".to_string()],
        )
        .unwrap();
        assert!(
            updated.contains(concat!(
                "        - ☑️ [#subagent:worker#1] pick: leave them out\n",
                "        - first\n",
                "        - second\n",
                "  - 🙋☑️ [#subagent:parent#1] Resolve the open operator action.\n",
                "- later work\n",
            )),
            "{updated}"
        );
        assert!(
            !updated.contains("\n- first\n"),
            "follow-up must stay nested:\n{updated}"
        );
    }

    /// `#parentstrike` live shape (sdk-dev.md 2026-11-23): the operator
    /// typed `#justdoit` under a `🙋` operator-verify follow-up row. Its
    /// follow-ups belong after that row, at its depth. Nested inside it they
    /// turned the finished sign-in row into a group parent that no agent
    /// path could close.
    #[test]
    fn followups_of_a_reply_under_an_operator_verify_row_land_after_that_row() {
        let doc = concat!(
            "<!-- agent:run id=main subagents -->\n",
            "- ### [#q-aaaa00000001] follow-up: agent: find why it was delivered. [#q-aaaa00000002]\n",
            "  - **Response [#r-0123456789ab]**\n",
            "    - **State:** Waiting on operator input.\n",
            "    - 🙋 [#q-bbbb00000001] follow-up: operator: sign in to the admin console. [operator-verify] [#q-bbbb00000002]\n",
            "      - ☑️ [#subagent:justdoit#1] #justdoit\n",
            "- 🙋 [#q-aaaa00000002] follow-up: human (owner): decide visibility. [operator-verify] [#q-dddd00000001]\n",
            "<!-- /agent:run -->\n",
        );
        let updated = plan_queue_followups(
            doc,
            "main",
            "☑️ [#subagent:justdoit#1] #justdoit",
            &[
                "[#justdoit] follow-up: human (owner): decide moderation. [operator-verify]"
                    .to_string(),
                "[#justdoit] follow-up: agent: open the config PR.".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            updated,
            concat!(
                "<!-- agent:run id=main subagents -->\n",
                "- ### [#q-aaaa00000001] follow-up: agent: find why it was delivered. [#q-aaaa00000002]\n",
                "  - **Response [#r-0123456789ab]**\n",
                "    - **State:** Waiting on operator input.\n",
                "    - 🙋 [#q-bbbb00000001] follow-up: operator: sign in to the admin console. [operator-verify] [#q-bbbb00000002]\n",
                "      - ☑️ [#subagent:justdoit#1] #justdoit\n",
                "    - [#justdoit] follow-up: human (owner): decide moderation. [operator-verify]\n",
                "    - [#justdoit] follow-up: agent: open the config PR.\n",
                "- 🙋 [#q-aaaa00000002] follow-up: human (owner): decide visibility. [operator-verify] [#q-dddd00000001]\n",
                "<!-- /agent:run -->\n",
            )
        );
    }

    /// A follow-up at the origin's depth must not take a later sibling that
    /// already belonged to the parent, including one that follows a prose line.
    #[test]
    fn followup_does_not_adopt_children_that_already_belonged_to_the_parent() {
        let doc = concat!(
            "<!-- agent:run id=main -->\n",
            "- parent work\n",
            "  - origin work\n",
            "note that stays with the parent\n",
            "  - sibling child that already belonged to the parent\n",
            "- later work\n",
            "<!-- /agent:run -->\n",
        );
        let updated = plan_queue_followups(
            doc,
            "main",
            "origin work",
            &["follow up on an action item from parent".to_string()],
        )
        .unwrap();
        assert_eq!(
            updated,
            concat!(
                "<!-- agent:run id=main -->\n",
                "- parent work\n",
                "  - origin work\n",
                "  - follow up on an action item from parent\n",
                "note that stays with the parent\n",
                "  - sibling child that already belonged to the parent\n",
                "- later work\n",
                "<!-- /agent:run -->\n",
            )
        );
    }

    /// An ordered parent's other child stays a sibling of the nested origin.
    /// The follow-up is at the origin's indent, not a new parent of that child.
    #[test]
    fn followup_does_not_adopt_children_of_an_ordered_parent() {
        let doc = concat!(
            "<!-- agent:run id=main -->\n",
            "1. parent work\n",
            "   - origin work\n",
            "   - sibling child\n",
            "- later work\n",
            "<!-- /agent:run -->\n",
        );
        let updated = plan_queue_followups(
            doc,
            "main",
            "origin work",
            &["follow up on an action item from parent".to_string()],
        )
        .unwrap();
        assert_eq!(
            updated,
            concat!(
                "<!-- agent:run id=main -->\n",
                "1. parent work\n",
                "   - origin work\n",
                "   - follow up on an action item from parent\n",
                "   - sibling child\n",
                "- later work\n",
                "<!-- /agent:run -->\n",
            )
        );
    }

    /// `#queueprojectiondrift`: pull 9 already had a reported child when its
    /// worker returned a follow-up. The new row is a sibling after the whole
    /// origin subtree; it must not steal the reported child. Operator-authored
    /// URLs also round-trip byte-for-byte.
    #[test]
    fn followup_lands_after_origin_subtree_without_reparenting_or_rewriting_urls() {
        let origin = "https://github.com/haiven-dev/haiven-cli/pull/9";
        let reported = "☑️ [#subagent:adversarial-pr-cli9#1] #adversarial-pr [#q-123]";
        let followup = "#gh-fix https://github.com/haiven-dev/haiven-cli/pull/9#discussion_r123";
        let doc = format!(
            "<!-- agent:run id=haiven-cli-prs subagents -->\n- {origin}\n  - {reported}\n- https://github.com/haiven-dev/haiven-cli/pull/10\n  - #adversarial-pr\n<!-- /agent:run -->\n"
        );

        let updated =
            plan_queue_followups(&doc, "haiven-cli-prs", origin, &[followup.to_string()]).unwrap();

        assert_eq!(
            updated,
            format!(
                "<!-- agent:run id=haiven-cli-prs subagents -->\n- {origin}\n  - {reported}\n- {followup}\n- https://github.com/haiven-dev/haiven-cli/pull/10\n  - #adversarial-pr\n<!-- /agent:run -->\n"
            )
        );
        assert!(updated.contains("https://github.com/"));
        assert!(!updated.contains("gi44hub.com"));
    }

    /// `#loopnoinsert` on this repository's `agent-doc-bugs.md` shape: the
    /// loop's "Watch …/issues" row has no copy in `agent:run id="main"`, so the
    /// follow-ups append to the end of `main`.
    #[test]
    fn followups_from_a_loop_only_origin_append_to_agent_run() {
        let doc = concat!(
            "## Queue: Main\n",
            "<!-- agent:run id=\"main\" subagents priority go -->\n",
            "- 🚧 [#subagent:strikeformat#1] The strikethrough is malformed.\n",
            "<!-- /agent:run -->\n\n",
            "## Run: Issues\n",
            "<!-- agent:loop id=issues interval=1h priority -->\n",
            "- 🚧 Watch https://github.com/btakita/agent-doc/issues for new issues.\n",
            "<!-- /agent:loop -->\n",
        );
        let updated = plan_queue_followups(
            doc,
            "issues",
            "Watch https://github.com/btakita/agent-doc/issues for new issues.",
            &["do [#gh363]".to_string()],
        )
        .unwrap();
        assert_eq!(
            updated,
            concat!(
                "## Queue: Main\n",
                "<!-- agent:run id=\"main\" subagents priority go -->\n",
                "- 🚧 [#subagent:strikeformat#1] The strikethrough is malformed.\n",
                "- do [#gh363]\n",
                "<!-- /agent:run -->\n\n",
                "## Run: Issues\n",
                "<!-- agent:loop id=issues interval=1h priority -->\n",
                "- 🚧 Watch https://github.com/btakita/agent-doc/issues for new issues.\n",
                "<!-- /agent:loop -->\n",
            )
        );
    }

    #[test]
    fn followups_from_a_loop_refuse_when_the_document_has_no_agent_run() {
        let doc = concat!(
            "<!-- agent:loop id=issues interval=1h -->\n",
            "- poll issues\n",
            "<!-- /agent:loop -->\n",
        );
        let err = plan_queue_followups(doc, "issues", "poll issues", &["do [#x]".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("no `agent:run`"), "{err}");
    }

    /// `#loopnoinsert`: `queue add` targets the selected queue only when it is
    /// an `agent:run`. With `main` drained the loop is the selected queue, but
    /// the inbound head still lands in `main`.
    #[test]
    fn inbound_append_never_targets_a_selected_loop() {
        let doc = concat!(
            "<!-- agent:run id=main go -->\n",
            "- ~~done earlier~~\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:loop id=issues interval=1h -->\n",
            "- poll issues\n",
            "<!-- /agent:loop -->\n",
        );
        let head = render_inbound_head("ci", None, "build failed", &[]);
        let InboundAppendPlan::Append { content, .. } =
            plan_inbound_append(doc, &head, "ci", None).unwrap()
        else {
            panic!("expected append");
        };
        assert_eq!(
            content,
            format!(
                concat!(
                    "<!-- agent:run id=main go -->\n",
                    "- ~~done earlier~~\n",
                    "- {}\n",
                    "<!-- /agent:run -->\n",
                    "<!-- agent:loop id=issues interval=1h -->\n",
                    "- poll issues\n",
                    "<!-- /agent:loop -->\n",
                ),
                head
            )
        );
    }

    /// `#followuporiginmarkers`: `queue report-complete` reads the origin
    /// back as `☑️ [#subagent:x#1] do [#id] ⟦published⟧`, and an operator
    /// types `do [#id]` or `[#id]`. Every form must find the row whether it
    /// is a `### ` navigation heading or a plain list row, with any
    /// lifecycle decoration, and land after its whole subtree.
    #[test]
    fn followup_origin_matches_heading_and_list_rows_in_every_decoration() {
        let origins = [
            "☑️ [#subagent:x#1] do [#id] ⟦published⟧",
            "🚧 [#subagent:x#2] do [#id]",
            "### ☑️ [#subagent:x#1] do [#id] ⟦published⟧",
            "do [#id] ⟦published⟧",
            "do [#id]",
            "[#id]",
            "[#ID]",
        ];
        for row in [
            "### ☑️ [#subagent:x#1] do [#id] ⟦published⟧",
            "### 🚧 [#subagent:x#1] do [#id]",
            "### do [#id]",
            "☑️ [#subagent:x#1] do [#id] ⟦published⟧",
            "🚧 [#subagent:x#3] do [#id]",
            "do [#id] ⟦published⟧",
            "do [#id]",
        ] {
            let doc = format!(
                "<!-- agent:run id=\"main\" subagents go -->\n\
                 - ### ~~do [#done] ⟦published⟧~~\n\
                 - {row}\n  - push\n\
                 - ### later work\n\
                 <!-- /agent:run -->\n"
            );
            for origin in origins {
                let updated = plan_queue_followups(&doc, "main", origin, &["fix it".to_string()])
                    .unwrap_or_else(|err| panic!("row {row:?} origin {origin:?}: {err:#}"));
                assert!(
                    updated.contains(&format!("- {row}\n  - push\n- fix it\n- ### later work\n")),
                    "row {row:?} origin {origin:?}:\n{updated}"
                );
            }
        }
    }

    /// A struck heading row is closed work: neither its text nor its id is a
    /// placement target, and a second live row with the same id makes the
    /// plain id form ambiguous rather than guessed.
    #[test]
    fn followup_origin_skips_struck_heading_rows_and_fails_closed_on_shared_ids() {
        let items = vec!["fix it".to_string()];
        let struck = concat!(
            "<!-- agent:run id=main -->\n",
            "- ### ~~do [#id] ⟦published⟧~~\n",
            "- ~### do [#id]~\n",
            "<!-- /agent:run -->\n",
        );
        for origin in ["do [#id] ⟦published⟧", "do [#id]", "[#id]"] {
            let err = plan_queue_followups(struck, "main", origin, &items)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not found"), "{origin:?}: {err}");
        }

        let shared = concat!(
            "<!-- agent:run id=main -->\n",
            "- ### ☑️ [#subagent:a#1] do [#id] ⟦published⟧\n",
            "- ### #auth do [#id]\n",
            "<!-- /agent:run -->\n",
        );
        let err = plan_queue_followups(shared, "main", "[#id]", &items)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous"), "{err}");
        // The exact work text still names one row.
        let updated = plan_queue_followups(shared, "main", "do [#id]", &items).unwrap();
        assert!(
            updated.contains("do [#id] ⟦published⟧\n- fix it\n- ### #auth do [#id]\n"),
            "{updated}"
        );
    }

    #[test]
    fn followups_fail_closed_on_wrong_queue_or_ambiguous_origin() {
        let doc = concat!(
            "<!-- agent:queue id=main -->\n",
            "- do [#same]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:queue id=issues -->\n",
            "- do [#same]\n",
            "- do [#same]\n",
            "<!-- /agent:queue -->\n",
        );
        let items = vec!["follow-up".to_string()];
        assert!(plan_queue_followups(doc, "missing", "do [#same]", &items).is_err());
        assert!(plan_queue_followups(doc, "issues", "do [#missing]", &items).is_err());
        assert!(plan_queue_followups(doc, "issues", "do [#same]", &items).is_err());
    }

    #[test]
    fn same_key_is_a_duplicate_but_a_struck_head_is_not() {
        let head = render_inbound_head("ci", Some("k1"), "first wording", &[]);
        let InboundAppendPlan::Append { content, .. } =
            plan_inbound_append(DOC, &head, "ci", Some("k1")).unwrap()
        else {
            panic!("expected append");
        };
        let again = render_inbound_head("ci", Some("k1"), "second wording", &[]);
        assert_eq!(
            plan_inbound_append(&content, &again, "ci", Some("k1")).unwrap(),
            InboundAppendPlan::Duplicate {
                existing: head.clone()
            }
        );
        // Another source with the same key is a different head.
        let other = render_inbound_head("unity", Some("k1"), "x", &[]);
        assert!(matches!(
            plan_inbound_append(&content, &other, "unity", Some("k1")).unwrap(),
            InboundAppendPlan::Append { .. }
        ));
        // Once the head is consumed (struck), the key may enter again.
        let struck = content.replace(&format!("- {head}"), &format!("- ~~{head}~~"));
        assert!(matches!(
            plan_inbound_append(&struck, &again, "ci", Some("k1")).unwrap(),
            InboundAppendPlan::Append { .. }
        ));
    }

    #[test]
    fn keyless_identical_text_is_a_duplicate() {
        let head = render_inbound_head("ci", None, "fix the build", &[]);
        let InboundAppendPlan::Append { content, .. } =
            plan_inbound_append(DOC, &head, "ci", None).unwrap()
        else {
            panic!("expected append");
        };
        assert!(matches!(
            plan_inbound_append(&content, &head, "ci", None).unwrap(),
            InboundAppendPlan::Duplicate { .. }
        ));
    }

    #[test]
    fn inbound_head_is_drainable_free_text() {
        let head = render_inbound_head("ci", Some("k"), "PlayerSpec failed in play mode", &[]);
        assert!(crate::queue_continuation::is_drainable_queue_head(&head));
        let doc = DOC.replace("- current task\n", &format!("- {head}\n"));
        assert_eq!(
            crate::queue_heads::classify_active_queue_head(&doc).unwrap(),
            crate::queue_heads::ActiveQueueHeadKind::FreeText
        );
    }

    #[test]
    fn missing_queue_component_is_refused() {
        let err = plan_inbound_append("# no queue\n", "[from:ci] x", "ci", None).unwrap_err();
        assert!(err.to_string().contains("no agent:run component"), "{err}");
    }
}
