//! Exact document commit during the editing phase of a live turn.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::process::Command;

use agent_doc_controller_io::project_controller::{
    LiveTurnCommitOutcome, LiveTurnCommitPublication, LiveTurnQueueSettlement,
};
use agent_doc_element::element::{self, Component};
use agent_doc_git::doc_stem_or;
use agent_doc_git_io::ref_cas::GitRefCas;
use agent_doc_git_io::transaction::{
    CommitFencePhase, CommitTransactionError, CommitTransactionFence, LiveTurnGitOperation,
    ensure_live_turn_git_available, stage_and_commit_live_turn_cut_once,
};
use agent_doc_merge::document_cell::{
    DocumentCellMutation, apply_document_cell_mutation, node_key_identity, project_document,
    project_document_spans,
};
use agent_doc_template::escaped_conversation_range_outside_exchange;
use anyhow::{Context, Result};

const STRUCTURE_WAIT: &str = "occurrence structure change waits for closeout";
const COMPOSE_WAIT: &str = "compose cannot rebuild the occurrence losslessly from the cell values";

#[derive(Debug)]
enum LiveTurnCleanCommitPlan {
    NothingToCommit,
    Groups(Vec<UserChangeGroup>),
    Defer(&'static str),
}

#[derive(Debug, Clone)]
struct UserChangeGroup {
    id: String,
    order: usize,
    item_ids: BTreeSet<String>,
    edits: Vec<UserEdit>,
    /// Set when the group needs a structure change and must not be published.
    blocked: Option<&'static str>,
}

#[derive(Debug, Clone)]
enum UserEdit {
    Occurrence {
        component: String,
        occurrence: usize,
        body: String,
        /// Set when the opening tag differs only by a consumed control token
        /// (`go` / `start` / `stop` / `pause`). The body edit publishes that tag
        /// with it; any other marker change still waits for closeout.
        open_tag: Option<String>,
    },
    Cell {
        component: String,
        occurrence: usize,
        identity: String,
        /// `None` removes the cell. The identity order is the observed document.
        desired: Option<String>,
        current_order: Vec<String>,
    },
    ExchangeInsert {
        text: String,
        head_prefix: String,
    },
    Unscoped {
        gaps: Vec<String>,
        names: Vec<String>,
    },
}

/// Group settled user cells against `head`. Global structure failures defer
/// the whole document. Exchange text at or after the boundary, a differing
/// recap, and the open response are not groups.
fn live_turn_clean_commit_document(head: &str, current: &str) -> LiveTurnCleanCommitPlan {
    use LiveTurnCleanCommitPlan::*;
    if head == current {
        return NothingToCommit;
    }
    if element::structural_corruption_reason(head).is_some()
        || element::structural_corruption_reason(current).is_some()
    {
        return Defer("document structure is ambiguous");
    }
    let (Ok(head_components), Ok(current_components)) =
        (element::parse(head), element::parse(current))
    else {
        return Defer("document parse failed");
    };
    let (Ok(head_exchange), Ok(current_exchange)) = (
        one_component(&head_components, "exchange"),
        one_component(&current_components, "exchange"),
    ) else {
        return Defer("exchange structure differs or is missing");
    };
    let (Some(head_exchange), Some(current_exchange)) = (head_exchange, current_exchange) else {
        return Defer("exchange structure differs or is missing");
    };
    let head_body = head_exchange.content(head);
    let current_body = current_exchange.content(current);
    let head_boundaries = element::structural_boundary_ranges(head_body);
    let current_boundaries = element::structural_boundary_ranges(current_body);
    let (head_prefix, current_prefix) =
        match (head_boundaries.as_slice(), current_boundaries.as_slice()) {
            ([before], [after]) => {
                if head_body[before.clone()] != current_body[after.clone()] {
                    return Defer("boundary marker differs");
                }
                let strip_markers = agent_doc_document::transient_markers::strip_head_markers;
                let head_prefix = &head_body[..before.start];
                let current_prefix = &current_body[..after.start];
                if !strip_markers(current_prefix)
                    .trim_end()
                    .starts_with(strip_markers(head_prefix).trim_end())
                {
                    return Defer("exchange prefix was rewritten");
                }
                (
                    Some(head_prefix.to_string()),
                    Some(current_prefix.to_string()),
                )
            }
            ([], []) if head_body == current_body => (None, None),
            _ => return Defer("unique structural boundary missing"),
        };
    let (Ok(head_recap), Ok(current_recap)) = (
        one_component(&head_components, "recap"),
        one_component(&current_components, "recap"),
    ) else {
        return Defer("recap structure is ambiguous");
    };
    match (&head_recap, &current_recap) {
        (Some(head_recap), Some(current_recap)) => {
            let overlaps = |left: &Component, right: &Component| {
                left.open_start < right.close_end && right.open_start < left.close_end
            };
            if overlaps(&head_exchange, head_recap) || overlaps(&current_exchange, current_recap) {
                return Defer("recap overlaps the exchange");
            }
        }
        (None, Some(_)) | (Some(_), None) => return Defer("recap structure changed"),
        (None, None) => {}
    }

    let mut groups = Vec::new();
    groups.extend(component_groups(
        head,
        current,
        &head_components,
        &current_components,
    ));
    if let (Some(head_prefix), Some(current_prefix)) = (head_prefix, current_prefix) {
        groups.extend(exchange_insert_groups(
            &head_prefix,
            &current_prefix,
            current_exchange.open_start,
        ));
    }
    groups.extend(unscoped_group(
        head,
        current,
        &current_components,
        &current_exchange,
    ));
    let mirrored = mirrored_backlog_ids(head);
    let mirrored = mirrored
        .union(&mirrored_backlog_ids(current))
        .cloned()
        .collect();
    let mut groups = join_mirrored_groups(groups, &mirrored);
    groups.sort_by(|left, right| left.order.cmp(&right.order).then(left.id.cmp(&right.id)));
    if groups.is_empty() {
        NothingToCommit
    } else {
        Groups(groups)
    }
}

fn one_component(components: &[Component], name: &str) -> Result<Option<Component>, ()> {
    let mut matches = components.iter().filter(|component| component.name == name);
    let first = matches.next().cloned();
    if matches.next().is_none() {
        Ok(first)
    } else {
        Err(())
    }
}

fn component_by_occurrence<'a>(
    components: &'a [Component],
    name: &str,
    occurrence: usize,
) -> Option<&'a Component> {
    components
        .iter()
        .filter(|component| component.name == name)
        .nth(occurrence)
}

fn component_groups(
    head: &str,
    current: &str,
    head_components: &[Component],
    current_components: &[Component],
) -> Vec<UserChangeGroup> {
    let mut names = BTreeSet::new();
    for component in head_components.iter().chain(current_components) {
        if component.name != "exchange" {
            names.insert(component.name.clone());
        }
    }
    let mut groups = Vec::new();
    for name in names {
        let head_count = head_components
            .iter()
            .filter(|component| component.name == name)
            .count();
        let current_count = current_components
            .iter()
            .filter(|component| component.name == name)
            .count();
        let count = head_count.max(current_count);
        for occurrence in 0..count {
            let parent = component_by_occurrence(head_components, &name, occurrence);
            let observed = component_by_occurrence(current_components, &name, occurrence);
            groups.extend(component_group(
                head, current, &name, occurrence, parent, observed,
            ));
        }
    }
    groups
}

fn component_group(
    head: &str,
    current: &str,
    name: &str,
    occurrence: usize,
    parent: Option<&Component>,
    observed: Option<&Component>,
) -> Vec<UserChangeGroup> {
    let order = observed
        .or(parent)
        .map(|component| component.open_start)
        .unwrap_or(0);
    let id = format!("{name}:{occurrence}");
    let (Some(parent), Some(observed)) = (parent, observed) else {
        return vec![blocked_group(id, order, STRUCTURE_WAIT)];
    };
    let parent_body = parent.content(head);
    let observed_body = observed.content(current);
    let parent_open = &head[parent.open_start..parent.open_end];
    let observed_open = &current[observed.open_start..observed.open_end];
    let parent_close = &head[parent.close_start..parent.close_end];
    let observed_close = &current[observed.close_start..observed.close_end];
    let control_only = parent_close == observed_close
        && control_token_only_open_change(parent_open, observed_open);
    let markers_differ = parent_open != observed_open || parent_close != observed_close;
    if name == "recap" {
        return if markers_differ {
            vec![blocked_group(id, order, STRUCTURE_WAIT)]
        } else {
            Vec::new()
        };
    }
    if markers_differ && !control_only {
        return vec![blocked_group(id, order, STRUCTURE_WAIT)];
    }
    if parent_body == observed_body && !control_only {
        return Vec::new();
    }
    if name == "todo"
        && let Some(groups) = todo_item_groups(head, current, name, occurrence, order)
    {
        return groups;
    }
    let mut item_ids = bracket_ids(parent_body);
    item_ids.extend(bracket_ids(observed_body));
    vec![UserChangeGroup {
        id,
        order,
        item_ids,
        edits: vec![UserEdit::Occurrence {
            component: name.to_string(),
            occurrence,
            body: observed_body.to_string(),
            open_tag: control_only.then(|| observed_open.to_string()),
        }],
        blocked: None,
    }]
}

fn blocked_group(id: String, order: usize, reason: &'static str) -> UserChangeGroup {
    UserChangeGroup {
        id,
        order,
        item_ids: BTreeSet::new(),
        edits: Vec::new(),
        blocked: Some(reason),
    }
}

fn todo_item_groups(
    head: &str,
    current: &str,
    name: &str,
    occurrence: usize,
    fallback_order: usize,
) -> Option<Vec<UserChangeGroup>> {
    let parent_items = keyed_items(head, name, occurrence)?;
    let current_items = keyed_items(current, name, occurrence)?;
    if !unique_identities(&parent_items) || !unique_identities(&current_items) {
        return None;
    }
    let parent_values: std::collections::HashMap<&str, &str> = parent_items
        .iter()
        .map(|(identity, value)| (identity.as_str(), value.as_str()))
        .collect();
    let current_order: Vec<String> = current_items
        .iter()
        .map(|(identity, _)| identity.clone())
        .collect();
    let mut groups = Vec::new();
    for (identity, value) in &current_items {
        if parent_values.get(identity.as_str()).copied() == Some(value.as_str()) {
            continue;
        }
        groups.push(cell_group(CellGroupInput {
            order_doc: current,
            id_doc: head,
            name,
            occurrence,
            identity,
            desired: Some(value.clone()),
            current_order: &current_order,
            fallback_order,
        }));
    }
    for (identity, _) in &parent_items {
        if current_order.iter().any(|item| item == identity) {
            continue;
        }
        groups.push(cell_group(CellGroupInput {
            order_doc: head,
            id_doc: head,
            name,
            occurrence,
            identity,
            desired: None,
            current_order: &current_order,
            fallback_order: span_order(head, identity).unwrap_or(fallback_order),
        }));
    }
    Some(groups)
}

struct CellGroupInput<'a> {
    order_doc: &'a str,
    id_doc: &'a str,
    name: &'a str,
    occurrence: usize,
    identity: &'a str,
    desired: Option<String>,
    current_order: &'a [String],
    fallback_order: usize,
}

fn cell_group(input: CellGroupInput<'_>) -> UserChangeGroup {
    let CellGroupInput {
        order_doc,
        id_doc,
        name,
        occurrence,
        identity,
        desired,
        current_order,
        fallback_order,
    } = input;
    let mut item_ids = desired.as_deref().map(bracket_ids).unwrap_or_default();
    if let Some(items) = keyed_items(id_doc, name, occurrence)
        && let Some((_, value)) = items.iter().find(|(item, _)| item == identity)
    {
        item_ids.extend(bracket_ids(value));
    }
    UserChangeGroup {
        id: identity.to_string(),
        order: span_order(order_doc, identity).unwrap_or(fallback_order),
        item_ids,
        edits: vec![UserEdit::Cell {
            component: name.to_string(),
            occurrence,
            identity: identity.to_string(),
            desired,
            current_order: current_order.to_vec(),
        }],
        blocked: None,
    }
}

fn keyed_items(doc: &str, name: &str, occurrence: usize) -> Option<Vec<(String, String)>> {
    let occurrence = project_document(doc)
        .into_iter()
        .find(|item| item.component == name && item.occurrence == occurrence)?;
    Some(
        occurrence
            .items
            .into_iter()
            .map(|(key, value)| (node_key_identity(&key).to_string(), value))
            .collect(),
    )
}

fn unique_identities(items: &[(String, String)]) -> bool {
    let mut seen = HashSet::new();
    items
        .iter()
        .all(|(identity, _)| seen.insert(identity.as_str()))
}

fn span_order(doc: &str, identity: &str) -> Option<usize> {
    project_document_spans(doc)?
        .into_iter()
        .find(|span| span.identity == identity)
        .map(|span| span.span.start)
}

fn exchange_insert_groups(
    head_prefix: &str,
    current_prefix: &str,
    exchange_open: usize,
) -> Vec<UserChangeGroup> {
    let strip = agent_doc_document::transient_markers::strip_head_markers;
    if strip(current_prefix).trim_end() == strip(head_prefix).trim_end() {
        return Vec::new();
    }
    if !current_prefix.starts_with(head_prefix) {
        return vec![blocked_group(
            "exchange:0".to_string(),
            exchange_open,
            COMPOSE_WAIT,
        )];
    }
    let extra = &current_prefix[head_prefix.len()..];
    let pieces = split_exchange_append(extra);
    pieces
        .iter()
        .enumerate()
        .filter(|(_, (is_response, _, text))| !is_response && !text.is_empty())
        .filter(|(index, _)| !steering_owned_by_following_response(&pieces, *index))
        .map(|(index, (_, start, text))| {
            let start = *start;
            let mut item_ids = bracket_ids(text);
            UserChangeGroup {
                id: format!("exchange:0:{index}"),
                order: exchange_open + head_prefix.len() + start,
                item_ids: std::mem::take(&mut item_ids),
                edits: vec![UserEdit::ExchangeInsert {
                    text: text.to_string(),
                    head_prefix: head_prefix.to_string(),
                }],
                blocked: None,
            }
        })
        .collect()
}

fn split_exchange_append(extra: &str) -> Vec<(bool, usize, &str)> {
    let mut pieces = Vec::new();
    let mut start = 0usize;
    let mut pos = 0usize;
    let mut is_response = false;
    for line in extra.split_inclusive('\n') {
        if line.trim_start().starts_with("### Re:") && (pos == 0 || !is_response) {
            if pos > start {
                pieces.push((is_response, start, &extra[start..pos]));
            }
            start = pos;
            is_response = true;
        }
        pos += line.len();
    }
    if start < extra.len() {
        pieces.push((is_response, start, &extra[start..]));
    }
    pieces
}

/// An open `❯` draft that sits in front of an uncommitted `### Re:` checkpoint
/// belongs to that checkpoint. A `❯` prompt with no following response is a
/// settled exchange cell.
fn steering_owned_by_following_response(pieces: &[(bool, usize, &str)], index: usize) -> bool {
    let (_, _, text) = pieces[index];
    if !is_steering_block(text) {
        return false;
    }
    pieces[index + 1..]
        .iter()
        .any(|(is_response, _, _)| *is_response)
}

fn is_steering_block(text: &str) -> bool {
    let mut saw_prompt = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('❯') {
            return false;
        }
        saw_prompt = true;
    }
    saw_prompt
}

fn unscoped_group(
    head: &str,
    current: &str,
    current_components: &[Component],
    exchange: &Component,
) -> Vec<UserChangeGroup> {
    let parent_top = top_level(head);
    let current_top = top_level(current);
    let dropped =
        escaped_conversation_range_outside_exchange(current, current_components, exchange);
    let parent_gaps = gap_text(head, &parent_top, None);
    let current_gaps = gap_text(current, &current_top, dropped);
    if gaps_match_for_publish(&parent_gaps, &current_gaps) {
        return Vec::new();
    }
    let order = parent_gaps
        .iter()
        .zip(&current_gaps)
        .enumerate()
        .find(|(_, (parent, observed))| parent != observed)
        .map(|(index, _)| gap_ranges(current, &current_top)[index].0)
        .unwrap_or(0);
    let names_match = parent_top.len() == current_top.len()
        && parent_top
            .iter()
            .zip(&current_top)
            .all(|(parent, observed)| parent.name == observed.name);
    let markers_match = names_match
        && parent_top
            .iter()
            .zip(&current_top)
            .all(|(parent, observed)| {
                open_tags_match_for_publish(
                    &head[parent.open_start..parent.open_end],
                    &current[observed.open_start..observed.open_end],
                ) && head[parent.close_start..parent.close_end]
                    == current[observed.close_start..observed.close_end]
            });
    if !markers_match {
        return vec![blocked_group("unscoped".to_string(), order, STRUCTURE_WAIT)];
    }
    vec![UserChangeGroup {
        id: "unscoped".to_string(),
        order,
        item_ids: BTreeSet::new(),
        edits: vec![UserEdit::Unscoped {
            gaps: current_gaps,
            names: current_top
                .iter()
                .map(|component| component.name.clone())
                .collect(),
        }],
        blocked: None,
    }]
}

fn top_level(doc: &str) -> Vec<Component> {
    let Ok(components) = element::parse(doc) else {
        return Vec::new();
    };
    let mut top = Vec::new();
    for (index, component) in components.iter().enumerate() {
        let nested = components.iter().enumerate().any(|(other, parent)| {
            other != index
                && parent.open_start <= component.open_start
                && component.close_end <= parent.close_end
                && (parent.open_start < component.open_start
                    || component.close_end < parent.close_end)
        });
        if !nested {
            top.push(component.clone());
        }
    }
    top.sort_by_key(|component| component.open_start);
    top
}

fn gap_ranges(doc: &str, tops: &[Component]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    for component in tops {
        ranges.push((cursor, component.open_start));
        cursor = component.close_end;
    }
    ranges.push((cursor, doc.len()));
    ranges
}

/// Escaped conversation leaves a bare `###` and blank lines behind. Those are
/// the tail's scaffolding, not a separate unscoped edit.
fn gaps_match_for_publish(parent: &[String], current: &[String]) -> bool {
    parent.len() == current.len()
        && parent
            .iter()
            .zip(current)
            .all(|(parent, observed)| gap_substance(parent) == gap_substance(observed))
}

fn gap_substance(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && trimmed != "###"
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn gap_text(doc: &str, tops: &[Component], dropped: Option<(usize, usize)>) -> Vec<String> {
    gap_ranges(doc, tops)
        .into_iter()
        .map(|(start, end)| {
            let gap = &doc[start..end];
            let Some((drop_start, drop_end)) = dropped else {
                return gap.to_string();
            };
            let cut_start = drop_start.max(start);
            let cut_end = drop_end.min(end);
            if cut_start >= cut_end {
                return gap.to_string();
            }
            let mut text = String::new();
            text.push_str(&gap[..cut_start - start]);
            text.push_str(&gap[cut_end - start..]);
            text
        })
        .collect()
}

fn mirrored_backlog_ids(doc: &str) -> HashSet<String> {
    let Ok(components) = element::parse(doc) else {
        return HashSet::new();
    };
    agent_doc_queue::backlog_sync::collect_backlog_queue_sync(&components, doc)
        .into_iter()
        .flat_map(|request| request.ids)
        .map(|id| id.to_ascii_lowercase())
        .collect()
}

fn join_mirrored_groups(
    groups: Vec<UserChangeGroup>,
    mirrored: &HashSet<String>,
) -> Vec<UserChangeGroup> {
    let keys: Vec<BTreeSet<String>> = groups
        .iter()
        .map(|group| {
            group
                .item_ids
                .iter()
                .filter(|id| mirrored.contains(&id.to_ascii_lowercase()))
                .cloned()
                .collect()
        })
        .collect();
    let mut parent: Vec<usize> = (0..groups.len()).collect();
    let find = |parent: &mut [usize], mut index: usize| -> usize {
        while parent[index] != index {
            parent[index] = parent[parent[index]];
            index = parent[index];
        }
        index
    };
    for left in 0..groups.len() {
        for right in left + 1..groups.len() {
            if keys[left].is_empty()
                || keys[right].is_empty()
                || keys[left].intersection(&keys[right]).next().is_none()
            {
                continue;
            }
            let left_root = find(&mut parent, left);
            let right_root = find(&mut parent, right);
            if left_root != right_root {
                parent[right_root] = left_root;
            }
        }
    }
    let mut buckets: Vec<Vec<UserChangeGroup>> = (0..groups.len()).map(|_| Vec::new()).collect();
    for (index, group) in groups.into_iter().enumerate() {
        let root = find(&mut parent, index);
        buckets[root].push(group);
    }
    buckets
        .into_iter()
        .filter(|bucket| !bucket.is_empty())
        .map(|bucket| {
            let mut bucket = bucket.into_iter();
            let mut joined = bucket.next().expect("bucket is non-empty");
            for group in bucket {
                joined = merge_groups(joined, group);
            }
            joined
        })
        .collect()
}

fn merge_groups(mut into: UserChangeGroup, other: UserChangeGroup) -> UserChangeGroup {
    if into.blocked.is_none() {
        into.blocked = other.blocked;
    }
    into.order = into.order.min(other.order);
    into.item_ids.extend(other.item_ids);
    into.edits.extend(other.edits);
    let mut ids: Vec<&str> = into.id.split('+').chain(other.id.split('+')).collect();
    ids.sort_unstable();
    ids.dedup();
    into.id = ids.join("+");
    into
}

fn bracket_ids(text: &str) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find("[#") {
        rest = &rest[start + 2..];
        let end = rest.find(']').unwrap_or(rest.len());
        let id = &rest[..end];
        if !id.is_empty()
            && id.chars().all(|character| {
                character.is_ascii_alphanumeric() || character == '-' || character == '_'
            })
        {
            ids.insert(id.to_string());
        }
        if end < rest.len() {
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    ids
}

/// Finish a debounced request owned by the project controller. One observation
/// publishes every ready user-change group, in document order, through the
/// same compare-and-swap as the single live-turn cut. The caller's fence runs
/// before each publication.
pub fn commit_clean_document_during_live_turn(
    file: &Path,
    current: &str,
    queue_settlement: Option<&LiveTurnQueueSettlement>,
    publish: &LiveTurnCommitPublication<'_>,
) -> Result<LiveTurnCommitOutcome> {
    let (git_root, resolved) = agent_doc_git_io::dirs::resolve_to_git_root(file)
        .with_context(|| format!("live turn clean commit git root for {}", file.display()))?;
    let (_, submodule) = agent_doc_git_io::dirs::narrow_to_submodule(&git_root, &resolved);
    if submodule {
        return defer(file, "submodule pointer is owned by closeout");
    }
    if let Err(error) = ensure_live_turn_git_available(&git_root) {
        if error.is::<LiveTurnGitOperation>() {
            return defer(file, &error.to_string());
        }
        return Err(error);
    }
    agent_doc_git_io::transaction::recover_live_turn_index(&git_root)?;
    let Some(expected_oid) = head_oid(&git_root)? else {
        return Ok(LiveTurnCommitOutcome::Settled);
    };
    let Some(head) = agent_doc_git_io::revision::show_rev(&resolved, &expected_oid)? else {
        return Ok(LiveTurnCommitOutcome::Settled);
    };
    let groups = match live_turn_clean_commit_document(&head, current) {
        LiveTurnCleanCommitPlan::NothingToCommit => return Ok(LiveTurnCommitOutcome::Settled),
        LiveTurnCleanCommitPlan::Defer(reason) => return defer(file, reason),
        LiveTurnCleanCommitPlan::Groups(groups) => groups,
    };
    let ClassifiedUserChanges { ready, held } =
        classify_groups(file, &head, current, groups, queue_settlement)?;
    for (group, reason) in &held {
        log_group_defer(file, &group.id, reason);
    }
    let mut expected_oid = expected_oid;
    let mut published = false;
    for group in ready {
        let Some(oid) = head_oid(&git_root)? else {
            break;
        };
        if oid != expected_oid {
            return Ok(LiveTurnCommitOutcome::GitParentSuperseded {
                detail: format!("HEAD is {oid}, planned parent was {expected_oid}"),
            });
        }
        let Some(parent_text) = agent_doc_git_io::revision::show_rev(&resolved, &oid)? else {
            break;
        };
        if group_already_published(&parent_text, &group) {
            continue;
        }
        let candidate = match apply_user_change_group(&parent_text, &group) {
            Ok(candidate) if candidate != parent_text => candidate,
            Ok(_) => continue,
            Err(reason) => {
                log_group_defer(file, &group.id, &reason);
                continue;
            }
        };
        if let Some(reason) = group_hold_reason(file, &parent_text, &candidate, queue_settlement)? {
            log_group_defer(file, &group.id, &reason);
            continue;
        }
        let message = user_change_message(file, &group);
        let fence = LiveTurnRefFence { publish };
        let basis = agent_doc_snapshot_io::document_baseline_basis(file)?;
        let receipt = match stage_and_commit_live_turn_cut_once(
            &git_root, &resolved, &candidate, &message, &oid, &fence,
        ) {
            Ok(receipt) => receipt,
            Err(CommitTransactionError::RetryableHeadMoved { detail }) => {
                return Ok(LiveTurnCommitOutcome::GitParentSuperseded { detail });
            }
            Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => {
                anyhow::bail!("live turn clean commit index lock during {phase}: {detail}");
            }
            Err(CommitTransactionError::IgnoredPath { .. }) => {
                return Ok(if published {
                    LiveTurnCommitOutcome::Committed
                } else {
                    LiveTurnCommitOutcome::Settled
                });
            }
            Err(CommitTransactionError::Fatal(error)) if error.is::<LiveTurnGitOperation>() => {
                return defer(file, &error.to_string());
            }
            Err(CommitTransactionError::Fatal(error)) => return Err(error),
        };
        let strip = agent_doc_document::transient_markers::strip_head_markers;
        if basis
            .content()
            .is_none_or(|baseline| baseline == parent_text || strip(baseline) == parent_text)
            && let Err(error) = agent_doc_snapshot_io::advance_document_baseline_from_git(
                file,
                basis,
                &receipt.new,
                candidate,
            )
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "live_turn_clean_commit_baseline_failed file={} head={} error={error:#}",
                    file.display(),
                    receipt.new,
                ),
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_turn_user_commit file={} head={} ids={}",
                file.display(),
                receipt.new,
                group.id,
            ),
        );
        expected_oid = receipt.new;
        published = true;
    }
    Ok(if published {
        LiveTurnCommitOutcome::Committed
    } else {
        LiveTurnCommitOutcome::Settled
    })
}

struct ClassifiedUserChanges {
    ready: Vec<UserChangeGroup>,
    held: Vec<(UserChangeGroup, String)>,
}

fn classify_groups(
    file: &Path,
    head: &str,
    current: &str,
    groups: Vec<UserChangeGroup>,
    settlement: Option<&LiveTurnQueueSettlement>,
) -> Result<ClassifiedUserChanges> {
    let mut ready = Vec::new();
    let mut held = Vec::new();
    for group in groups {
        if let Some(reason) = group.blocked {
            held.push((group, reason.to_string()));
            continue;
        }
        let candidate = match apply_user_change_group(head, &group) {
            Ok(candidate) => candidate,
            Err(reason) => {
                held.push((group, reason));
                continue;
            }
        };
        if candidate == head {
            continue;
        }
        if let Some(reason) = group_hold_reason(file, head, &candidate, settlement)? {
            held.push((group, reason));
        } else {
            ready.push(group);
        }
    }
    absorb_held_todos(&mut ready, &mut held);
    let _ = current;
    Ok(ClassifiedUserChanges { ready, held })
}

fn absorb_held_todos(ready: &mut Vec<UserChangeGroup>, held: &mut [(UserChangeGroup, String)]) {
    let held_ids: BTreeSet<String> = held
        .iter()
        .flat_map(|(group, _)| group.item_ids.iter().cloned())
        .collect();
    let mut remaining = Vec::new();
    for group in ready.drain(..) {
        let shares_held_id =
            is_todo_group(&group) && group.item_ids.iter().any(|id| held_ids.contains(id));
        if !shares_held_id {
            remaining.push(group);
            continue;
        }
        let Some(index) = held.iter().position(|(held_group, _)| {
            held_group
                .item_ids
                .iter()
                .any(|id| group.item_ids.contains(id))
        }) else {
            remaining.push(group);
            continue;
        };
        let (held_group, _) = &mut held[index];
        let placeholder = UserChangeGroup {
            id: String::new(),
            order: 0,
            item_ids: BTreeSet::new(),
            edits: Vec::new(),
            blocked: None,
        };
        *held_group = merge_groups(std::mem::replace(held_group, placeholder), group);
    }
    *ready = remaining;
}

fn is_todo_group(group: &UserChangeGroup) -> bool {
    !group.edits.is_empty()
        && group.edits.iter().all(|edit| match edit {
            UserEdit::Cell { component, .. } | UserEdit::Occurrence { component, .. } => {
                component == "todo"
            }
            _ => false,
        })
}

fn group_hold_reason(
    file: &Path,
    parent: &str,
    candidate: &str,
    settlement: Option<&LiveTurnQueueSettlement>,
) -> Result<Option<String>> {
    if let Err(error) =
        super::guard_committable_document_content(file, candidate, "live_turn_candidate")
    {
        return Ok(Some(format!("{error:#}").replace('\n', " ")));
    }
    if !queue_cut_converged(file, parent, candidate, settlement)? {
        return Ok(Some(
            "queue change awaits lifecycle convergence".to_string(),
        ));
    }
    if requires_closeout_companions(file, parent, candidate)? {
        return Ok(Some(
            "document change has closeout companion effects".to_string(),
        ));
    }
    Ok(None)
}

fn group_already_published(parent: &str, group: &UserChangeGroup) -> bool {
    apply_user_change_group(parent, group)
        .ok()
        .is_some_and(|candidate| candidate == parent)
}

fn apply_user_change_group(parent: &str, group: &UserChangeGroup) -> Result<String, String> {
    let occurrences: Vec<(String, usize, String, Option<String>)> = group
        .edits
        .iter()
        .filter_map(|edit| match edit {
            UserEdit::Occurrence {
                component,
                occurrence,
                body,
                open_tag,
            } => Some((
                component.clone(),
                *occurrence,
                body.clone(),
                open_tag.clone(),
            )),
            _ => None,
        })
        .collect();
    let mut doc = if occurrences.is_empty() {
        parent.to_string()
    } else {
        apply_occurrences(parent, &occurrences)?
    };
    for edit in &group.edits {
        doc = match edit {
            UserEdit::Occurrence { .. } => doc,
            UserEdit::Cell {
                component,
                occurrence,
                identity,
                desired,
                current_order,
            } => apply_cell(
                &doc,
                component,
                *occurrence,
                identity,
                desired.as_deref(),
                current_order,
            )?,
            UserEdit::ExchangeInsert { text, head_prefix } => {
                apply_exchange_insert(&doc, text, head_prefix)?
            }
            UserEdit::Unscoped { gaps, names } => apply_unscoped(&doc, gaps, names)?,
        };
    }
    Ok(doc)
}

fn apply_occurrences(
    parent: &str,
    targets: &[(String, usize, String, Option<String>)],
) -> Result<String, String> {
    let components = element::parse(parent).map_err(|_| COMPOSE_WAIT.to_string())?;
    let mut spans = Vec::new();
    for (name, occurrence, body, open_tag) in targets {
        let Some(component) = component_by_occurrence(&components, name, *occurrence) else {
            return Err(COMPOSE_WAIT.to_string());
        };
        spans.push((
            component.open_start,
            component.open_end,
            component.close_start,
            body.clone(),
            open_tag.clone(),
        ));
    }
    spans.sort_by_key(|span| std::cmp::Reverse(span.0));
    let mut doc = parent.to_string();
    for (open_start, open_end, close_start, body, open_tag) in &spans {
        if let Some(open_tag) = open_tag {
            let mut replacement = open_tag.clone();
            replacement.push_str(body);
            doc.replace_range(*open_start..*close_start, &replacement);
        } else {
            doc.replace_range(*open_end..*close_start, body);
        }
    }
    let check = element::parse(&doc).map_err(|_| COMPOSE_WAIT.to_string())?;
    for (name, occurrence, body, open_tag) in targets {
        let Some(component) = component_by_occurrence(&check, name, *occurrence) else {
            return Err(COMPOSE_WAIT.to_string());
        };
        if component.content(&doc) != body {
            return Err(COMPOSE_WAIT.to_string());
        }
        if let Some(open_tag) = open_tag
            && &doc[component.open_start..component.open_end] != open_tag
        {
            return Err(COMPOSE_WAIT.to_string());
        }
    }
    Ok(doc)
}

/// A queue opening tag whose only difference is a consumed control token
/// (`go`, `start`, `stop`, `pause`, or `auto`) is the same marker. Queue
/// maintenance strips that token when a deletion drains, and the live-turn
/// commit must publish the drained body with the stripped tag.
fn publishable_open_tag(tag: &str) -> String {
    agent_doc_queue::document_queue::strip_control_from_tag(
        &agent_doc_queue::document_queue::strip_auto_from_tag(tag),
    )
}

fn open_tags_match_for_publish(parent_open: &str, observed_open: &str) -> bool {
    parent_open == observed_open
        || publishable_open_tag(parent_open) == publishable_open_tag(observed_open)
}

fn control_token_only_open_change(parent_open: &str, observed_open: &str) -> bool {
    parent_open != observed_open && open_tags_match_for_publish(parent_open, observed_open)
}

fn apply_cell(
    doc: &str,
    component: &str,
    occurrence: usize,
    identity: &str,
    desired: Option<&str>,
    current_order: &[String],
) -> Result<String, String> {
    let parent_items =
        keyed_items(doc, component, occurrence).ok_or_else(|| COMPOSE_WAIT.to_string())?;
    let mutation = match desired {
        Some(value) => {
            if parent_items
                .iter()
                .any(|(item, existing)| item == identity && existing == value)
            {
                return Ok(doc.to_string());
            }
            if parent_items.iter().any(|(item, _)| item == identity) {
                DocumentCellMutation::Set {
                    component: component.to_string(),
                    occurrence,
                    identity: identity.to_string(),
                    value: value.to_string(),
                }
            } else {
                DocumentCellMutation::Insert {
                    component: component.to_string(),
                    occurrence,
                    identity: identity.to_string(),
                    value: value.to_string(),
                    index: insert_index(&parent_items, current_order, identity),
                }
            }
        }
        None => {
            if !parent_items.iter().any(|(item, _)| item == identity) {
                return Ok(doc.to_string());
            }
            DocumentCellMutation::Remove {
                component: component.to_string(),
                occurrence,
                identity: identity.to_string(),
            }
        }
    };
    let updated =
        apply_document_cell_mutation(doc, &mutation).map_err(|_| COMPOSE_WAIT.to_string())?;
    let after =
        keyed_items(&updated, component, occurrence).ok_or_else(|| COMPOSE_WAIT.to_string())?;
    match desired {
        Some(value) => {
            if after
                .iter()
                .find(|(item, _)| item == identity)
                .map(|(_, text)| text.as_str())
                != Some(value)
            {
                return Err(COMPOSE_WAIT.to_string());
            }
        }
        None => {
            if after.iter().any(|(item, _)| item == identity) {
                return Err(COMPOSE_WAIT.to_string());
            }
        }
    }
    for (item, value) in &parent_items {
        if item == identity {
            continue;
        }
        if after
            .iter()
            .find(|(after_item, _)| after_item == item)
            .map(|(_, text)| text.as_str())
            != Some(value.as_str())
        {
            return Err(COMPOSE_WAIT.to_string());
        }
    }
    if desired.is_some() {
        for (item, _) in &after {
            if item == identity {
                continue;
            }
            if !parent_items
                .iter()
                .any(|(parent_item, _)| parent_item == item)
            {
                return Err(COMPOSE_WAIT.to_string());
            }
        }
    }
    Ok(updated)
}

fn insert_index(
    parent_items: &[(String, String)],
    current_order: &[String],
    identity: &str,
) -> usize {
    let position = current_order
        .iter()
        .position(|item| item == identity)
        .unwrap_or(current_order.len());
    current_order[..position]
        .iter()
        .rev()
        .find_map(|predecessor| {
            parent_items
                .iter()
                .position(|(item, _)| item == predecessor)
                .map(|index| index + 1)
        })
        .unwrap_or(0)
}

fn apply_exchange_insert(doc: &str, text: &str, head_prefix: &str) -> Result<String, String> {
    if exchange_prefix_has_insert(doc, text, head_prefix) {
        return Ok(doc.to_string());
    }
    let components = element::parse(doc).map_err(|_| COMPOSE_WAIT.to_string())?;
    let Some(exchange) =
        one_component(&components, "exchange").map_err(|_| COMPOSE_WAIT.to_string())?
    else {
        return Err(COMPOSE_WAIT.to_string());
    };
    let body = exchange.content(doc);
    let ranges = element::structural_boundary_ranges(body);
    let [range] = ranges.as_slice() else {
        return Err(COMPOSE_WAIT.to_string());
    };
    let mut new_body = String::new();
    new_body.push_str(&body[..range.start]);
    new_body.push_str(text);
    new_body.push_str(&body[range.start..]);
    Ok(exchange.replace_content(doc, &new_body))
}

fn exchange_prefix_has_insert(doc: &str, text: &str, head_prefix: &str) -> bool {
    let Ok(components) = element::parse(doc) else {
        return false;
    };
    let Ok(Some(exchange)) = one_component(&components, "exchange") else {
        return false;
    };
    let body = exchange.content(doc);
    let ranges = element::structural_boundary_ranges(body);
    let [range] = ranges.as_slice() else {
        return false;
    };
    let Some(appended) = body[..range.start].strip_prefix(head_prefix) else {
        return false;
    };
    appended.contains(text)
}

fn apply_unscoped(doc: &str, gaps: &[String], names: &[String]) -> Result<String, String> {
    let tops = top_level(doc);
    if tops.len() != names.len()
        || tops
            .iter()
            .zip(names)
            .any(|(component, name)| component.name != *name)
        || gaps.len() != tops.len() + 1
    {
        return Err(COMPOSE_WAIT.to_string());
    }
    let mut out = String::new();
    for (index, component) in tops.iter().enumerate() {
        out.push_str(&gaps[index]);
        out.push_str(&doc[component.open_start..component.close_end]);
    }
    out.push_str(gaps.last().unwrap_or(&String::new()));
    Ok(out)
}

fn user_change_message(file: &Path, group: &UserChangeGroup) -> String {
    let subject = format!(
        "agent-doc({}): commit settled user cells during live turn",
        doc_stem_or(file, "unknown"),
    );
    let mut lines = Vec::new();
    for edit in &group.edits {
        let line = match edit {
            UserEdit::Occurrence {
                component,
                occurrence,
                ..
            }
            | UserEdit::Cell {
                component,
                occurrence,
                ..
            } => format!("{component}:{occurrence}"),
            UserEdit::ExchangeInsert { .. } => "exchange:0".to_string(),
            UserEdit::Unscoped { .. } => "unscoped".to_string(),
        };
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines.sort();
    for id in &group.item_ids {
        lines.push(format!("id:{id}"));
    }
    if lines.is_empty() {
        subject
    } else {
        format!("{subject}\n\n{}", lines.join("\n"))
    }
}

fn log_group_defer(file: &Path, group_id: &str, reason: &str) {
    let reason = reason.replace('\n', " ");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "live_turn_clean_commit_deferred file={} group={group_id} reason={reason}",
            file.display(),
        ),
    );
}

fn queue_cut_converged(
    file: &Path,
    head: &str,
    candidate: &str,
    settlement: Option<&LiveTurnQueueSettlement>,
) -> Result<bool> {
    use agent_doc_queue::backlog_sync::collect_backlog_queue_sync;
    use agent_doc_queue::document_queue::{self, QueueEntry};
    use agent_doc_queue::queue_graph::is_loop_queue;
    use agent_doc_queue::queue_projection::queue_entry_do_id;
    use agent_doc_queue::queue_set::QueueSet;

    let head_components = element::parse(head)?;
    let head_queues = QueueSet::parse(head, &head_components)?;
    let candidate_components = element::parse(candidate)?;
    let queues = QueueSet::parse(candidate, &candidate_components)?;
    let tombstones = agent_doc_queue_io::queue_tombstone::current_tombstones(file);

    // A duplicate-free cut may still erase the evidence queue maintenance
    // uses to suppress a deleted mirror row. Only active rows are deletion
    // anchors. Keep that evidence in HEAD through a strike while the backlog
    // item is still mirrorable, so deleting the struck row before maintenance
    // can still record its tombstone.
    let mirrored_ids = [
        collect_backlog_queue_sync(&head_components, head),
        collect_backlog_queue_sync(&candidate_components, candidate),
    ]
    .into_iter()
    .flatten()
    .flat_map(|request| request.ids)
    .map(|id| id.to_ascii_lowercase())
    .collect::<HashSet<_>>();
    for before in head_queues.blocks() {
        if mirrored_ids.is_empty() || is_loop_queue(before.component) {
            continue;
        }
        let after = queues.block(&before.id);
        if after.is_some_and(|queue| queue.entries == before.entries) {
            continue;
        }
        let remaining_active_ids = after
            .into_iter()
            .flat_map(|queue| {
                queue
                    .entries
                    .iter()
                    .filter(|entry| matches!(entry, QueueEntry::Prompt(_)))
                    .filter_map(queue_entry_do_id)
            })
            .collect::<HashSet<_>>();
        if before
            .entries
            .iter()
            .filter(|entry| matches!(entry, QueueEntry::Prompt(_)))
            .filter_map(queue_entry_do_id)
            .any(|id| {
                mirrored_ids.contains(&id)
                    && !remaining_active_ids.contains(&id)
                    && !tombstones.contains(&id)
            })
        {
            return Ok(false);
        }
    }
    for queue in queues.blocks() {
        let body = queue.component.content(candidate);
        let before = head_queues.block(&queue.id);
        if before.is_some_and(|old| old.component.content(head) == body) {
            continue;
        }
        let baseline = before.map(|old| old.entries.as_slice()).unwrap_or_default();
        if document_queue::converge_queue_via_lifecycle(&queue.entries, baseline, &tombstones)
            .is_some()
            && !settlement.is_some_and(|receipt| receipt.matches(&queue.id, baseline, body))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn requires_closeout_companions(file: &Path, head: &str, candidate: &str) -> Result<bool> {
    // The normal closeout owns both archive families. A single-file commit
    // cannot take the evidence that tells closeout which rows still need them.
    let decision_trailers = agent_doc_decision_io::trailers_for_diff(head, candidate);
    if !decision_trailers.decision_ids.is_empty()
        || !decision_trailers.response_ids.is_empty()
        || !agent_doc_archive_io::affected_response_ids_for_commit(file, Some(head), candidate)?
            .is_empty()
        || !agent_doc_archive_io::unindexed_inline_response_projection_ids(file, candidate)?
            .is_empty()
    {
        return Ok(true);
    }
    let before_archive =
        agent_doc_element_backlog_io::done_archive::configured_external_done_archive(file, head)?;
    let after_archive =
        agent_doc_element_backlog_io::done_archive::configured_external_done_archive(
            file, candidate,
        )?;
    if before_archive != after_archive {
        return Ok(true);
    }
    if after_archive.is_some()
        && !agent_doc_element_backlog_io::done_archive::unarchived_completed_items_dropped_since(
            file, head, candidate,
        )?
        .is_empty()
    {
        return Ok(true);
    }
    for path in super::binary_owned_commit_side_effects(file, candidate)? {
        let on_disk = match std::fs::read_to_string(&path) {
            Ok(content) => Some(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if on_disk != agent_doc_git_io::revision::show_head(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn defer(file: &Path, reason: &str) -> Result<LiveTurnCommitOutcome> {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "live_turn_clean_commit_deferred file={} reason={reason}",
            file.display(),
        ),
    );
    Ok(LiveTurnCommitOutcome::Settled)
}

fn head_oid(git_root: &Path) -> Result<Option<String>> {
    let output = Command::new("git")
        .current_dir(git_root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .with_context(|| format!("rev-parse HEAD in {}", git_root.display()))?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string()))
}

struct LiveTurnRefFence<'a> {
    publish: &'a LiveTurnCommitPublication<'a>,
}

impl CommitTransactionFence for LiveTurnRefFence<'_> {
    fn ensure(&self, _target: &Path, _phase: CommitFencePhase) -> Result<()> {
        Ok(())
    }

    fn apply_ref_update(&self, apply: &mut dyn FnMut() -> Result<GitRefCas>) -> Result<GitRefCas> {
        let mut receipt = None;
        (self.publish)(&mut || {
            receipt = Some(apply()?);
            Ok(())
        })?;
        receipt.context("live turn clean commit was not published")
    }

    fn ref_updated(&self, _target: &Path) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const HEAD: &str = "\
<!-- agent:exchange -->
### History

Earlier turn.

<!-- agent:boundary:live1 -->
<!-- /agent:exchange -->

<!-- agent:run id=\"main\" -->
- existing item
<!-- /agent:run -->
";
    const BOUNDARY: &str = "<!-- agent:boundary:live1 -->";

    fn queued(content: &str) -> String {
        content.replace("- existing item", "- existing item\n- new queue text")
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn init_repo(repo: &Path) {
        git(repo, &["init", "-q"]);
        git(repo, &["config", "user.name", "Test"]);
        git(repo, &["config", "user.email", "test@example.org"]);
        git(repo, &["config", "commit.gpgsign", "false"]);
    }

    fn fixture(content: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        fs::create_dir(repo.path().join(".agent-doc")).unwrap();
        let doc = repo.path().join("session.md");
        fs::write(&doc, content).unwrap();
        git(repo.path(), &["add", "session.md"]);
        git(repo.path(), &["commit", "-qm", "initial"]);
        (repo, doc)
    }

    fn commit(file: &Path, content: &str) -> Result<bool> {
        Ok(
            commit_clean_document_during_live_turn(file, content, None, &|publish| publish())?
                == LiveTurnCommitOutcome::Committed,
        )
    }

    fn publishable_preview(head: &str, current: &str) -> String {
        let LiveTurnCleanCommitPlan::Groups(groups) =
            live_turn_clean_commit_document(head, current)
        else {
            return head.to_string();
        };
        let mut doc = head.to_string();
        for group in groups.iter().filter(|group| group.blocked.is_none()) {
            doc = apply_user_change_group(&doc, group).expect("publishable group composes");
        }
        doc
    }

    #[test]
    fn cumulative_live_turn_checkpoints_and_steering_stay_out_of_history() {
        let current = HEAD.replace(
            BOUNDARY,
            &format!("{BOUNDARY}\n❯ unfinished operator draft"),
        );
        let mut content = current;
        for response in [
            "### Re: status\n\nFirst checkpoint.",
            "### Re: status\n\nLater checkpoint.",
        ] {
            content = agent_doc_merge::response_cell::supersede_uncommitted_response_tail(
                &content, HEAD, response,
            )
            .unwrap()
            .content;
            assert!(matches!(
                live_turn_clean_commit_document(HEAD, &content),
                LiveTurnCleanCommitPlan::NothingToCommit,
            ));
            assert_eq!(publishable_preview(HEAD, &queued(&content)), queued(HEAD),);
        }
        assert!(content.contains("unfinished operator draft"));
        assert!(content.contains("Later checkpoint."));
    }

    #[test]
    fn a_live_turn_checkpoint_keeps_replaceable_recap_text_out_of_git() {
        let head = format!("<!-- agent:recap -->\nSettled recap.\n<!-- /agent:recap -->\n\n{HEAD}");
        let (repo, doc) = fixture(&head);
        let checkpoint = "### Re: status\n\nReplaceable status.";
        let projection = agent_doc_merge::response_cell::supersede_uncommitted_response_tail(
            &head, &head, checkpoint,
        )
        .unwrap();
        let current = agent_doc_element::recap::project_in_progress_turn_status(
            &projection.content,
            &agent_doc_element::recap::excerpt_turn_status(checkpoint),
        )
        .unwrap();
        assert!(current.contains("<!-- recap-status -->\nReplaceable status."));
        fs::write(&doc, &current).unwrap();
        assert!(!commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
        let current = queued(&current);
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(
            git(repo.path(), &["show", "HEAD:session.md"]),
            queued(&head)
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);
    }

    #[test]
    fn a_live_turn_queue_replay_cannot_become_authored_multiplicity() {
        use agent_doc_queue::document_queue;
        let head = HEAD.replace("- existing item", "- do [#alpha]");
        let (repo, doc) = fixture(&head);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &head, |_, _| {}).unwrap();
        let replay = head.replace("- do [#alpha]", "- do [#alpha]\n- do [#alpha]");
        fs::write(&doc, &replay).unwrap();
        assert!(!commit(&doc, &replay).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(head.as_str()),
        );

        let head = HEAD.replace("- existing item", "- parent\n  - #address");
        let (repo, doc) = fixture(&head);
        let baseline_body = "- parent\n  - #address\n";
        let repeated_body = "- parent\n  - #address\n  - #address\n";
        let entries = document_queue::parse(baseline_body).unwrap();
        let allowances = document_queue::operator_repeated_queue_identity_allowances(
            &entries,
            &["\n  - #address\n".to_string()],
        );
        let converged = document_queue::converge_queue_via_lifecycle_with_operator_evidence(
            &document_queue::parse(repeated_body).unwrap(),
            &entries,
            &Default::default(),
            &Default::default(),
            &allowances,
        )
        .unwrap();
        let body = document_queue::render(&converged);
        let authored = head.replace(baseline_body, &body);
        let settlement = LiveTurnQueueSettlement::new("main".into(), &entries, &body);
        assert!(!settlement.matches("main", &entries, repeated_body));
        fs::write(&doc, &authored).unwrap();
        assert!(!commit(&doc, &authored).unwrap());
        assert_eq!(
            commit_clean_document_during_live_turn(
                &doc,
                &authored,
                Some(&settlement),
                &|publish| { publish() }
            )
            .unwrap(),
            LiveTurnCommitOutcome::Committed,
        );
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), authored);
    }

    #[test]
    fn a_fenced_live_turn_boundary_is_prose() {
        let example = format!("````markdown\n{BOUNDARY}\n```\n````\n");
        let head = HEAD.replace("Earlier turn.", &example);
        let (before, after) = head.rsplit_once(BOUNDARY).unwrap();
        let current = queued(&format!("{before}{BOUNDARY}\nDraft.{after}"));
        assert_eq!(publishable_preview(&head, &current), queued(&head));
    }

    #[test]
    fn missing_moved_or_ambiguous_live_turn_boundaries_fail_closed() {
        for (head, current) in [
            (HEAD, queued(&HEAD.replace(BOUNDARY, ""))),
            (
                HEAD,
                queued(&HEAD.replace(BOUNDARY, "<!-- agent:boundary:different -->")),
            ),
            (
                HEAD,
                queued(&HEAD.replace(BOUNDARY, &format!("{BOUNDARY}\n{BOUNDARY}"))),
            ),
            (HEAD, queued(&HEAD.replace("Earlier turn.", "Rewritten."))),
        ] {
            assert!(matches!(
                live_turn_clean_commit_document(head, &current),
                LiveTurnCleanCommitPlan::Defer(_),
            ));
        }
    }

    #[test]
    fn live_turn_leaves_conversation_that_preflight_relocates_out_of_git() {
        let (repo, doc) = fixture(HEAD);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, HEAD, |_, _| {}).unwrap();
        let outside = HEAD.replace(
            "<!-- /agent:exchange -->\n\n",
            "<!-- /agent:exchange -->\n\ndo [#misplaced]. Inspect the evidence\n###\n\n",
        );
        let preflight_repair = agent_doc_template::repair_prompt_tail_outside_exchange(&outside)
            .unwrap()
            .expect("preflight's supported prompt repair");
        assert!(
            preflight_repair
                .split_once("<!-- /agent:exchange -->")
                .unwrap()
                .0
                .contains("do [#misplaced]"),
        );
        fs::write(&doc, &outside).unwrap();
        assert!(!commit(&doc, &outside).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), HEAD);
        assert_eq!(fs::read_to_string(&doc).unwrap(), outside);
        let queued_outside = queued(&outside);
        fs::write(&doc, &queued_outside).unwrap();
        assert!(commit(&doc, &queued_outside).unwrap());
        let committed = git(repo.path(), &["show", "HEAD:session.md"]);
        assert_eq!(committed, queued(HEAD));
        assert!(
            !committed.contains("[#misplaced]"),
            "relocated conversation stays out of the user-change commit"
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), queued_outside);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(queued(HEAD).as_str()),
        );
        let repaired = queued(&preflight_repair);
        fs::write(&doc, &repaired).unwrap();
        assert!(
            !commit(&doc, &repaired).unwrap(),
            "relocating the prompt changes the exchange response identity, so it waits for closeout"
        );
        assert!(!git(repo.path(), &["show", "HEAD:session.md"]).contains("[#misplaced]"));
        assert_eq!(fs::read_to_string(&doc).unwrap(), repaired);
    }

    #[test]
    fn live_turn_leaves_a_welded_backlog_response_for_repair() {
        let head = format!(
            "{HEAD}\n<!-- agent:backlog -->\n- [ ] 🚧 [#plcite] push\n\
             - [ ] [#rotate-keys] Rotate terminal keys\n<!-- /agent:backlog -->\n"
        );
        let (repo, doc) = fixture(&head);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &head, |_, _| {}).unwrap();
        let welded = queued(&head).replace(
            "[#plcite] push\n",
            "[#plcite] push### Re: push — fable-5\n> **Queue prompt:** push\n\nPushed `main`.\n",
        );
        assert!(element::structural_corruption_reason(&welded).is_none());
        let error = super::super::guard_committable_document_content(&doc, &welded, "pre_stage")
            .expect_err("ordinary closeout recognizes the welded backlog response");
        assert!(error.to_string().contains("semantically corrupt"));
        assert!(error.to_string().contains("agent-doc repair"));
        fs::write(&doc, &welded).unwrap();

        assert!(commit(&doc, &welded).unwrap());
        assert_eq!(
            git(repo.path(), &["show", "HEAD:session.md"]),
            queued(&head)
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), welded);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(queued(&head).as_str()),
        );
        let closeout_error =
            super::super::guard_committable_document_content(&doc, &welded, "pre_stage")
                .expect_err("the welded backlog response still fails the closeout guard");
        assert!(closeout_error.to_string().contains("semantically corrupt"));
        let before_closeout = git(repo.path(), &["rev-parse", "HEAD"]);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &welded, |_, _| {}).unwrap();
        let closeout = super::super::commit(&doc);
        assert!(
            !matches!(closeout, Ok(true)),
            "closeout published the welded backlog response: {closeout:?}"
        );
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), before_closeout);
        assert_eq!(
            git(repo.path(), &["show", "HEAD:session.md"]),
            queued(&head)
        );
    }

    #[test]
    fn live_turn_index_recovery_precedes_same_document_closeout_promotion() {
        #[derive(Debug)]
        struct InterruptedAfterRef;

        impl CommitTransactionFence for InterruptedAfterRef {
            fn ensure(&self, _: &Path, _: CommitFencePhase) -> Result<()> {
                Ok(())
            }

            fn ref_updated(&self, _: &Path) {
                std::panic::panic_any(InterruptedAfterRef);
            }
        }

        let head = concat!(
            "---\nagent_doc_session: closeout-retry\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n### Re: Earlier\n\nEarlier response.\n",
            "<!-- agent:boundary:live1 -->\n<!-- /agent:exchange -->\n",
        );
        let response = head.replace(
            BOUNDARY,
            &format!("\n### Re: New\n\nNew exact response.\n{BOUNDARY}"),
        );
        let (repo, doc) = fixture(head);
        let root = repo.path();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(head), Some(head)).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &response, |_, _| {}).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "same_document_closeout",
            Some(&response),
            Some(&response),
        )
        .unwrap();
        fs::write(&doc, &response).unwrap();

        let interrupted = std::panic::catch_unwind(|| {
            agent_doc_git_io::transaction::stage_and_commit_exact_paths_once_with_fence(
                root,
                &doc,
                Some(&response),
                &[],
                "exact closeout",
                Some(&InterruptedAfterRef),
            )
        })
        .expect_err("stop ordinary publication at the ref/index boundary");
        assert!(interrupted.is::<InterruptedAfterRef>());
        let landed_head = git(root, &["rev-parse", "HEAD"]);
        assert!(git(root, &["show", "HEAD:session.md"]).contains("New exact response."));
        let inverse = git(root, &["diff", "--cached", "--", "session.md"]);
        assert!(inverse.contains("-New exact response."));
        let intent = root.join(".git/index.agent-doc-intent");
        let lock = root.join(".git/index.lock");
        assert!(intent.exists() && lock.exists());

        let error = super::super::commit(&doc)
            .expect_err("a potentially live native index lock must prevent terminal promotion");
        assert!(format!("{error:#}").contains("recover exact-path Git index"));
        assert!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .unwrap()
                .is_open()
        );
        assert!(intent.exists() && lock.exists());
        assert_eq!(
            git(root, &["diff", "--cached", "--", "session.md"]),
            inverse
        );

        // The test transaction unwound before installing its prepared index.
        // Simulate Git's normal stale-lock handling before retrying that document.
        fs::remove_file(lock).unwrap();
        fs::write(root.join("unrelated"), "operator stage\n").unwrap();
        git(root, &["add", "unrelated"]);
        assert!(!super::super::commit(&doc).unwrap());
        assert!(!intent.exists());
        assert_eq!(git(root, &["rev-parse", "HEAD"]), landed_head);
        assert_eq!(
            git(root, &["diff", "--cached", "--name-only"]),
            "unrelated\n"
        );
        assert_eq!(git(root, &["show", ":unrelated"]), "operator stage\n");
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .unwrap()
                .phase,
            agent_doc_turn::CyclePhase::Committed,
        );
    }

    #[test]
    fn live_turn_defers_to_git_worktree_operations_before_and_after_preparation() {
        let (repo, doc) = fixture(HEAD);
        let metadata = repo.path().join(".git");
        let paused_rebase = metadata.join("rebase-merge");
        fs::create_dir(&paused_rebase).unwrap();
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let initial = git(repo.path(), &["rev-parse", "HEAD"]);
        assert!(!commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), initial);
        fs::remove_dir(paused_rebase).unwrap();

        let merge = metadata.join("MERGE_HEAD");
        assert_eq!(
            commit_clean_document_during_live_turn(&doc, &current, None, &|publish| {
                fs::write(&merge, initial.as_bytes())?;
                publish()
            })
            .unwrap(),
            LiveTurnCommitOutcome::Settled,
        );
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), initial);
        assert!(git(repo.path(), &["diff", "--cached", "--name-only"]).is_empty());
        assert!(!metadata.join("index.lock").exists());
        assert!(!metadata.join("index.agent-doc-intent").exists());
        fs::remove_file(merge).unwrap();
        assert!(commit(&doc, &current).unwrap());
    }

    #[test]
    fn a_live_turn_cut_preserves_unrelated_staging_and_disk_edits() {
        let (repo, doc) = fixture(HEAD);
        fs::write(repo.path().join("unrelated"), "operator staged").unwrap();
        git(repo.path(), &["add", "unrelated"]);
        fs::write(repo.path().join("unrelated"), "operator working edit").unwrap();
        let current = queued(&HEAD.replace(BOUNDARY, &format!("{BOUNDARY}\nUnfinished.")));
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), queued(HEAD));
        assert_eq!(
            git(repo.path(), &["diff", "--cached", "--name-only"]),
            "unrelated\n"
        );
        assert_eq!(git(repo.path(), &["show", ":unrelated"]), "operator staged");
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            queued(HEAD),
        );
    }

    #[test]
    fn live_turn_index_contention_leaves_head_alone_and_retry_aligns_the_index() {
        let (repo, doc) = fixture(HEAD);
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let lock = repo.path().join(".git/index.lock");
        fs::write(&lock, "owned by Git").unwrap();
        let error = commit(&doc, &current).unwrap_err();
        assert!(error.to_string().contains("index lock"), "{error:#}");
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), HEAD);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "owned by Git");
        fs::remove_file(&lock).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert!(git(repo.path(), &["diff", "--cached", "--name-only"]).is_empty());
    }

    #[test]
    fn a_live_turn_commit_preserves_a_staged_document_edit() {
        let (repo, doc) = fixture(HEAD);
        fs::write(&doc, queued(HEAD)).unwrap();
        git(repo.path(), &["add", "session.md"]);
        let current = queued(&HEAD.replace("- existing item", "- later working edit"));
        fs::write(&doc, &current).unwrap();
        assert!(
            commit(&doc, &current)
                .unwrap_err()
                .to_string()
                .contains("real-index entry")
        );
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), HEAD);
        assert_eq!(git(repo.path(), &["show", ":session.md"]), queued(HEAD));
    }

    #[test]
    fn a_live_turn_head_race_leaves_the_winning_commit_and_real_index_intact() {
        let (repo, doc) = fixture(HEAD);
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let original = git(repo.path(), &["rev-parse", "HEAD"]);
        let tree = git(repo.path(), &["rev-parse", "HEAD^{tree}"]);
        let winner = git(
            repo.path(),
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                original.trim(),
                "-m",
                "winner",
            ],
        );
        assert!(matches!(
            commit_clean_document_during_live_turn(&doc, &current, None, &|publish| {
                git(
                    repo.path(),
                    &["update-ref", "HEAD", winner.trim(), original.trim()],
                );
                publish()
            })
            .unwrap(),
            LiveTurnCommitOutcome::GitParentSuperseded { .. }
        ));
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD"]), winner);
        assert!(git(repo.path(), &["diff", "--cached", "--name-only"]).is_empty());
        assert!(!repo.path().join(".git/index.lock").exists());
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD^"]), winner);
    }

    #[test]
    fn a_live_turn_baseline_receipt_cannot_overwrite_a_concurrent_closeout() {
        let (_repo, doc) = fixture(HEAD);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, HEAD, |_, _| {}).unwrap();
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        let closeout = current.replace("Earlier turn.", "The closeout response.");
        assert_eq!(
            commit_clean_document_during_live_turn(&doc, &current, None, &|publish| {
                publish()?;
                agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &closeout, |_, _| {})?;
                Ok(())
            })
            .unwrap(),
            LiveTurnCommitOutcome::Committed,
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            Some(closeout)
        );
    }

    #[test]
    fn submodule_live_turn_work_is_left_for_the_parent_pointer_closeout() {
        let (source, _) = fixture(HEAD);
        let (parent, _) = fixture(HEAD);
        git(
            parent.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.path().to_str().unwrap(),
                "nested",
            ],
        );
        git(parent.path(), &["commit", "-qm", "add submodule"]);
        let doc = parent.path().join("nested/session.md");
        let current = queued(HEAD);
        fs::write(&doc, &current).unwrap();
        assert!(!commit(&doc, &current).unwrap());
        assert_eq!(
            agent_doc_git_io::revision::show_head(&doc)
                .unwrap()
                .as_deref(),
            Some(HEAD)
        );
    }

    #[test]
    fn live_turn_archive_companions_stay_with_closeout() {
        let head = format!(
            "{HEAD}\n<!-- agent:backlog -->\n- [x] [#old] Completed\n<!-- /agent:backlog -->\n\n<!-- agent:done archive=\"session.done.md\" -->\n<!-- /agent:done -->\n"
        );
        let (repo, doc) = fixture(&head);
        let current = queued(&head.replace("- [x] [#old] Completed\n", ""));
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        let committed = git(repo.path(), &["show", "HEAD:session.md"]);
        assert!(committed.contains("new queue text"));
        assert!(
            committed.contains("[#old] Completed"),
            "the archive-bound backlog deletion stays out of the user-change commit"
        );
        assert!(!repo.path().join("session.done.md").exists());
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);

        let (repo, doc) = fixture(&head);
        let with_reference = head.replace(
            "- existing item",
            "- existing item\n  - **Response [#r-123456789abc]**\n    - **Timestamp** 2026-12-01\n    - **Summary** Result",
        );
        fs::write(&doc, &with_reference).unwrap();
        assert!(!commit(&doc, &with_reference).unwrap());
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), head);
    }

    fn with_todo(content: &str) -> String {
        format!("{content}\n<!-- agent:todo -->\n- [ ] [#alpha] keep\n<!-- /agent:todo -->\n")
    }

    fn user_change_subject() -> &'static str {
        "agent-doc(session): commit settled user cells during live turn"
    }

    #[test]
    fn two_independent_groups_commit_in_document_order_without_the_exchange_tail() {
        let head = with_todo(HEAD);
        let (repo, doc) = fixture(&head);
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &head, |_, _| {}).unwrap();
        let current = queued(&head.replace(BOUNDARY, &format!("{BOUNDARY}\n❯ unfinished")))
            .replace(
                "- [ ] [#alpha] keep\n",
                "- [ ] [#alpha] keep\n- [ ] [#beta] ship the cell\n",
            );
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(
            git(repo.path(), &["log", "-2", "--format=%s"]),
            format!("{}\n{}\n", user_change_subject(), user_change_subject())
        );
        let queue_diff = git(
            repo.path(),
            &["diff", "HEAD~2", "HEAD~1", "--", "session.md"],
        );
        let todo_diff = git(repo.path(), &["diff", "HEAD~1", "HEAD", "--", "session.md"]);
        assert!(queue_diff.contains("new queue text"), "{queue_diff}");
        assert!(!queue_diff.contains("[#beta]"), "{queue_diff}");
        assert!(!queue_diff.contains("unfinished"), "{queue_diff}");
        assert!(todo_diff.contains("[#beta]"), "{todo_diff}");
        assert!(!todo_diff.contains("new queue text"), "{todo_diff}");
        assert!(!todo_diff.contains("unfinished"), "{todo_diff}");
        let committed = git(repo.path(), &["show", "HEAD:session.md"]);
        assert!(committed.contains("new queue text"));
        assert!(committed.contains("[#beta]"));
        assert!(!committed.contains("unfinished"));
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(committed.as_str()),
        );
    }

    #[test]
    fn a_mirrored_backlog_id_is_one_group_and_a_missing_tombstone_does_not_block_a_todo() {
        let head = format!(
            "{}\n<!-- agent:backlog queue=sync -->\n- [ ] [#a] one\n<!-- /agent:backlog -->\n",
            HEAD.replace("- existing item", "- do [#a] one")
        );
        let (repo, doc) = fixture(&head);
        let revised = head
            .replace("- do [#a] one", "- do [#a] one revised")
            .replace("- [ ] [#a] one", "- [ ] [#a] one revised");
        fs::write(&doc, &revised).unwrap();
        let published = commit(&doc, &revised).unwrap();
        let committed = git(repo.path(), &["show", "HEAD:session.md"]);
        if published {
            assert_eq!(
                git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
                "2"
            );
            assert!(committed.contains("- do [#a] one revised"), "{committed}");
            assert!(committed.contains("- [ ] [#a] one revised"), "{committed}");
        } else {
            assert_eq!(committed, head);
        }
        assert_eq!(fs::read_to_string(&doc).unwrap(), revised);

        let head = with_todo(&head);
        let (repo, doc) = fixture(&head);
        let current = head.replace("- do [#a] one\n", "").replace(
            "- [ ] [#alpha] keep\n",
            "- [ ] [#alpha] keep\n- [ ] [#gamma] aside\n",
        );
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        let committed = git(repo.path(), &["show", "HEAD:session.md"]);
        assert!(committed.contains("- do [#a] one"), "{committed}");
        assert!(committed.contains("[#gamma]"), "{committed}");
        assert_eq!(
            git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "2"
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);
    }

    #[test]
    fn a_companion_bound_decision_stays_out_until_closeout_commits_it_with_the_response() {
        let head = format!(
            "{HEAD}\n<!-- agent:backlog -->\n- [ ] [#keep] filed\n<!-- /agent:backlog -->\n"
        );
        let (repo, doc) = fixture(&head);
        let current = queued(&head)
            .replace(
                "- [ ] [#keep] filed\n",
                "- [ ] [#keep] filed decision:DEC-live-turn\n",
            )
            .replace(
                BOUNDARY,
                &format!("### Re: decided\n\nRecorded it.\n{BOUNDARY}"),
            );
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        let user_commit = git(repo.path(), &["rev-parse", "HEAD"]);
        let user_doc = git(repo.path(), &["show", "HEAD:session.md"]);
        assert!(user_doc.contains("new queue text"), "{user_doc}");
        assert!(!user_doc.contains("decision:DEC-live-turn"), "{user_doc}");
        assert!(!user_doc.contains("### Re: decided"), "{user_doc}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), current);

        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &current, |_, _| {}).unwrap();
        assert!(super::super::commit(&doc).unwrap());
        assert_eq!(
            git(repo.path(), &["rev-parse", "HEAD^"]).trim(),
            user_commit.trim()
        );
        let closed = git(repo.path(), &["show", "HEAD:session.md"]);
        assert!(closed.contains("decision:DEC-live-turn"), "{closed}");
        assert!(closed.contains("### Re: decided"), "{closed}");
        assert!(closed.contains("new queue text"), "{closed}");
        assert_eq!(
            git(repo.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "3"
        );
    }

    #[test]
    fn a_superseded_parent_between_groups_keeps_the_first_commit() {
        let head = with_todo(HEAD);
        let (repo, doc) = fixture(&head);
        let current = queued(&head).replace(
            "- [ ] [#alpha] keep\n",
            "- [ ] [#alpha] keep\n- [ ] [#beta] ship the cell\n",
        );
        fs::write(&doc, &current).unwrap();
        let calls = std::cell::Cell::new(0);
        let outcome = commit_clean_document_during_live_turn(&doc, &current, None, &|publish| {
            let call = calls.get() + 1;
            calls.set(call);
            if call == 2 {
                let parent = git(repo.path(), &["rev-parse", "HEAD"]);
                let tree = git(repo.path(), &["rev-parse", "HEAD^{tree}"]);
                let foreign = git(
                    repo.path(),
                    &[
                        "commit-tree",
                        tree.trim(),
                        "-p",
                        parent.trim(),
                        "-m",
                        "foreign",
                    ],
                );
                git(
                    repo.path(),
                    &["update-ref", "HEAD", foreign.trim(), parent.trim()],
                );
            }
            publish()
        })
        .unwrap();
        assert!(matches!(
            outcome,
            LiveTurnCommitOutcome::GitParentSuperseded { .. }
        ));
        assert_eq!(calls.get(), 2);
        let foreign = git(repo.path(), &["rev-parse", "HEAD"]);
        let first = git(repo.path(), &["show", "HEAD^:session.md"]);
        assert!(first.contains("new queue text"), "{first}");
        assert!(!first.contains("[#beta]"), "{first}");
        assert_eq!(git(repo.path(), &["show", "HEAD:session.md"]), first);

        assert!(commit(&doc, &current).unwrap());
        assert_eq!(git(repo.path(), &["rev-parse", "HEAD^"]), foreign);
        let committed = git(repo.path(), &["show", "HEAD:session.md"]);
        assert!(committed.contains("new queue text"), "{committed}");
        assert!(committed.contains("[#beta]"), "{committed}");
        let subjects = git(repo.path(), &["log", "--format=%s"]);
        assert_eq!(
            subjects
                .lines()
                .filter(|line| *line == user_change_subject())
                .count(),
            2
        );
    }

    #[test]
    fn a_baseline_that_already_differs_from_the_parent_does_not_move() {
        let head = with_todo(HEAD);
        let (repo, doc) = fixture(&head);
        let unrelated = "unrelated baseline\n";
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, unrelated, |_, _| {}).unwrap();
        let current = queued(&head).replace(
            "- [ ] [#alpha] keep\n",
            "- [ ] [#alpha] keep\n- [ ] [#beta] ship the cell\n",
        );
        fs::write(&doc, &current).unwrap();
        assert!(commit(&doc, &current).unwrap());
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(unrelated),
        );
        let committed = git(repo.path(), &["show", "HEAD:session.md"]);
        assert!(committed.contains("new queue text"));
        assert!(committed.contains("[#beta]"));
        assert!(!committed.contains("unfinished"));
    }
}
