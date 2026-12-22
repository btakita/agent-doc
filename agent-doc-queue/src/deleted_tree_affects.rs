//! `#deletetreeaffects`: when the operator deletes a queue tree, prompt the
//! agent to check whether that tree blocks or otherwise affects any other
//! open item.
//!
//! A deleted tree is a struck queue row whose whole id-bearing subtree is
//! gone. Live-row deletion stays on `cancel_claimed` / `transient_removed`.
//! The prompt names open items the binary can see (a blocker clause, an
//! `after=` edge, a mention, or the same tracked id still open). The agent
//! still checks items the list misses, decides whether the deleted tree was
//! complete or moot, and updates the affected items. This module does not
//! edit those items.

use std::collections::HashSet;

use agent_doc_element::element;

use crate::document_queue::{self, QueueEntry, QueuePrompt};

/// Directive id rendered on the prompt.
pub const DIRECTIVE: &str = "#deletetreeaffects";

const AFFECTED_LIMIT: usize = 20;

/// How the deleted tree's own text records its outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletedDisposition {
    /// A `**State:**` line records `Complete.` and the tree does not say moot.
    Complete,
    /// The tree says moot and does not record `Complete.`.
    Moot,
    /// Both, or neither. The agent has to decide.
    Unrecorded,
}

impl DeletedDisposition {
    fn label(self) -> &'static str {
        match self {
            Self::Complete => {
                "complete — the deleted tree records **State:** Complete. Still check before \
                 updating affected items"
            }
            Self::Moot => {
                "moot — the deleted tree records moot. Still check before updating affected items"
            }
            Self::Unrecorded => {
                "not recorded in the deleted tree. Check whether it was complete or moot before \
                 updating affected items"
            }
        }
    }
}

/// Why an open item is named on the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffectRelation {
    /// The open item's own id is an id of the deleted tree.
    SameIdStillOpen,
    /// A stays-open blocker clause cites the deleted tree.
    Blocker,
    /// An `after=#id` edge cites the deleted tree.
    After,
    /// The open item mentions a deleted-tree id.
    Mentions,
}

impl AffectRelation {
    fn label(self) -> &'static str {
        match self {
            Self::SameIdStillOpen => "same id still open",
            Self::Blocker => "blocker",
            Self::After => "after",
            Self::Mentions => "mentions",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AffectedItem {
    relation: AffectRelation,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeletedTree {
    root_text: String,
    disposition: DeletedDisposition,
    ids: Vec<String>,
    affected: Vec<AffectedItem>,
}

/// The agent prompt for queue trees present in `baseline` and absent from
/// `current`. `None` when no struck tree was deleted.
pub fn render_prompt(baseline: &str, current: &str) -> Option<String> {
    let trees = deleted_trees(baseline, current);
    if trees.is_empty() {
        return None;
    }
    let mut out = String::from(
        "#deletetreeaffects: worker action is required for other open items. The operator \
         deleted a queue tree. Check whether it is a blocker for, or otherwise affects, any \
         other open item. If it does, check whether the deleted item was complete or moot, and \
         update the affected open items. Do this after spawn-first. Do not restore, release, \
         or requeue the deleted tree.\n",
    );
    for tree in &trees {
        out.push_str(&format!("\nDeleted tree: {}\n", one_line(&tree.root_text)));
        out.push_str(&format!(
            "Recorded disposition: {}.\n",
            tree.disposition.label()
        ));
        if tree.affected.is_empty() {
            out.push_str(
                "Affected open items: none recorded. Still check; an effect can be prose this \
                 list missed.\n",
            );
            continue;
        }
        out.push_str("Affected open items:\n");
        let shown = tree.affected.len().min(AFFECTED_LIMIT);
        for item in &tree.affected[..shown] {
            out.push_str(&format!(
                "- {}: {}\n",
                item.relation.label(),
                one_line(&item.text)
            ));
        }
        if tree.affected.len() > shown {
            out.push_str(&format!("- … and {} more\n", tree.affected.len() - shown));
        }
    }
    Some(out)
}

fn deleted_trees(baseline: &str, current: &str) -> Vec<DeletedTree> {
    let present_ids = document_row_ids(current);
    let present_keys = document_row_keys(current);
    let open_items = open_item_texts(current);
    let Ok(components) = element::parse(baseline) else {
        return Vec::new();
    };
    let mut trees = Vec::new();
    for component in components
        .into_iter()
        .filter(|component| component.name == "queue")
    {
        let body = component.content(baseline);
        let Ok(spanned) = document_queue::parse_spans(body) else {
            continue;
        };
        let entries = spanned
            .iter()
            .map(|(entry, _)| entry.clone())
            .collect::<Vec<_>>();
        let mut covered_until = 0usize;
        for index in 0..entries.len() {
            if index < covered_until {
                continue;
            }
            if let Some(root_text) = deleted_root_text(&entries[index]) {
                let end = subtree_end(&entries, index);
                if subtree_gone(&entries[index..end], &present_ids, &present_keys) {
                    let rows = &entries[index..end];
                    let ids = subtree_ids(rows);
                    let disposition = disposition_of(rows);
                    let affected = affected_open_items(&open_items, &ids);
                    trees.push(DeletedTree {
                        root_text,
                        disposition,
                        ids,
                        affected,
                    });
                    covered_until = end;
                    continue;
                }
            }
            // A tracked `do` folds a struck nested heading into its own prompt
            // text (`#queuenest` keeps `### ~~…~~` on the child, so it is not a
            // `Completed` entry). That heading is its own tree when the parent
            // stays and the heading is gone.
            if let Some(prompt) = row_prompt(&entries[index]) {
                trees.extend(folded_deleted_trees(
                    &prompt.text,
                    &present_ids,
                    &present_keys,
                    &open_items,
                ));
            }
        }
    }
    trees
}

/// Display text of a deleted-tree root, or `None` when the entry is not one.
///
/// A top-level strike is stored unwrapped on `Completed`. A nested
/// `### ~~…~~` heading stays wrapped on a `Prompt` because only column-zero
/// rows strip the navigation heading before strike parsing.
fn deleted_root_text(entry: &QueueEntry) -> Option<String> {
    let prompt = row_prompt(entry)?;
    if let Some(work) = prompt.text.lines().next().and_then(struck_work) {
        return Some(work.to_string());
    }
    matches!(entry, QueueEntry::Completed(_)).then(|| prompt.text.clone())
}

fn subtree_gone(
    rows: &[QueueEntry],
    present_ids: &HashSet<String>,
    present_keys: &HashSet<String>,
) -> bool {
    let Some(root) = rows.first().and_then(row_prompt) else {
        return false;
    };
    if !row_gone(&root.text, present_ids, present_keys) {
        return false;
    }
    rows.iter().skip(1).all(|entry| {
        let Some(prompt) = row_prompt(entry) else {
            return true;
        };
        if response_chrome(&prompt.text) {
            return true;
        }
        let ids = row_ids(&prompt.text);
        ids.is_empty() || ids.iter().all(|id| !present_ids.contains(id))
    })
}

fn row_gone(text: &str, present_ids: &HashSet<String>, present_keys: &HashSet<String>) -> bool {
    let ids = row_ids(text);
    if !ids.is_empty() {
        return ids.iter().all(|id| !present_ids.contains(id));
    }
    !present_keys.contains(&row_key(text))
}

fn subtree_end(entries: &[QueueEntry], index: usize) -> usize {
    let Some(indent) = entry_indent(&entries[index]) else {
        return index + 1;
    };
    let mut end = index + 1;
    while end < entries.len() {
        match entry_indent(&entries[end]) {
            Some(child) if child > indent => end += 1,
            Some(_) => break,
            None => break,
        }
    }
    end
}

/// Struck headings folded into a surviving row, each a deleted tree when that
/// heading and its id-bearing descendants are gone from the current document.
fn folded_deleted_trees(
    text: &str,
    present_ids: &HashSet<String>,
    present_keys: &HashSet<String>,
    open_items: &[String],
) -> Vec<DeletedTree> {
    let lines: Vec<&str> = text.lines().collect();
    let items = nested_list_items(&lines);
    let mut trees = Vec::new();
    let mut covered_line = 0usize;
    for item in &items {
        if item.line < covered_line {
            continue;
        }
        let Some(work) = struck_work(&item.content) else {
            continue;
        };
        let end_line = folded_subtree_end(&lines, item.line, item.indent);
        if !folded_subtree_gone(work, &lines, item.line, end_line, present_ids, present_keys) {
            continue;
        }
        let slice = &lines[item.line..end_line];
        let ids = folded_ids(work, slice);
        let affected = affected_open_items(open_items, &ids);
        trees.push(DeletedTree {
            root_text: work.to_string(),
            disposition: disposition_of_lines(slice.iter().copied()),
            ids,
            affected,
        });
        covered_line = end_line;
    }
    trees
}

struct NestedListItem {
    line: usize,
    indent: usize,
    content: String,
}

/// List rows after the head line. The head is the row that owns this text.
fn nested_list_items(lines: &[&str]) -> Vec<NestedListItem> {
    lines
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(line, text)| {
            let (indent, _, content) = document_queue::split_list_item(text)?;
            Some(NestedListItem {
                line,
                indent,
                content: content.to_string(),
            })
        })
        .collect()
}

fn folded_subtree_end(lines: &[&str], start: usize, indent: usize) -> usize {
    let mut end = start + 1;
    while end < lines.len() {
        let line = lines[end];
        if line.trim().is_empty() {
            end += 1;
            continue;
        }
        if line_indent(line) <= indent {
            break;
        }
        end += 1;
    }
    while end > start + 1 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    end
}

fn folded_subtree_gone(
    work: &str,
    lines: &[&str],
    start: usize,
    end: usize,
    present_ids: &HashSet<String>,
    present_keys: &HashSet<String>,
) -> bool {
    if !row_gone(work, present_ids, present_keys) {
        return false;
    }
    lines[start + 1..end].iter().all(|line| {
        let Some((_, _, content)) = document_queue::split_list_item(line) else {
            return true;
        };
        if response_chrome(content) {
            return true;
        }
        let ids = row_ids(content);
        ids.is_empty() || ids.iter().all(|id| !present_ids.contains(id))
    })
}

fn folded_ids(work: &str, lines: &[&str]) -> Vec<String> {
    let mut ids = Vec::new();
    push_ids(&mut ids, work);
    for line in lines.iter().skip(1) {
        let Some((_, _, content)) = document_queue::split_list_item(line) else {
            continue;
        };
        if response_chrome(content) {
            continue;
        }
        push_ids(&mut ids, content);
    }
    ids
}

fn push_ids(ids: &mut Vec<String>, text: &str) {
    for id in row_ids(text) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
}

fn subtree_ids(rows: &[QueueEntry]) -> Vec<String> {
    let mut ids = Vec::new();
    for entry in rows {
        let Some(text) = entry_text(entry) else {
            continue;
        };
        if response_chrome(text) {
            continue;
        }
        push_ids(&mut ids, text);
    }
    ids
}

fn disposition_of(rows: &[QueueEntry]) -> DeletedDisposition {
    disposition_of_lines(rows.iter().filter_map(entry_text).flat_map(str::lines))
}

fn disposition_of_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> DeletedDisposition {
    let mut saw_complete = false;
    let mut saw_moot = false;
    for line in lines {
        let body = line.trim().trim_start_matches("- ").trim();
        if let Some(value) = body.strip_prefix(crate::queue_consume::RESPONSE_STATE_LABEL) {
            let value = value.trim();
            if contains_moot_word(value) {
                saw_moot = true;
            } else if value.starts_with(crate::queue_consume::RESPONSE_STATE_COMPLETE)
                || value.eq_ignore_ascii_case("complete")
            {
                saw_complete = true;
            }
        } else if contains_moot_word(body) {
            saw_moot = true;
        }
    }
    match (saw_complete, saw_moot) {
        (true, false) => DeletedDisposition::Complete,
        (false, true) => DeletedDisposition::Moot,
        _ => DeletedDisposition::Unrecorded,
    }
}

fn affected_open_items(open_items: &[String], ids: &[String]) -> Vec<AffectedItem> {
    if ids.is_empty() {
        return Vec::new();
    }
    let mut affected = Vec::new();
    for text in open_items {
        let Some(relation) = relation_to(text, ids) else {
            continue;
        };
        if affected
            .iter()
            .any(|item: &AffectedItem| item.relation == relation && item.text == *text)
        {
            continue;
        }
        affected.push(AffectedItem {
            relation,
            text: text.clone(),
        });
    }
    affected
}

fn relation_to(text: &str, ids: &[String]) -> Option<AffectRelation> {
    let own = own_id(text);
    if own
        .as_ref()
        .is_some_and(|id| ids.iter().any(|deleted| deleted == id))
    {
        return Some(AffectRelation::SameIdStillOpen);
    }
    let hits = cited_deleted_ids(text, ids);
    if hits.is_empty() {
        return None;
    }
    let blockers = crate::queue_blocked::stays_open_blocker_ids(text);
    if hits
        .iter()
        .any(|id| blockers.iter().any(|blocker| blocker == id))
    {
        return Some(AffectRelation::Blocker);
    }
    let lower = text.to_ascii_lowercase();
    if hits
        .iter()
        .any(|id| lower.contains(&format!("after=#{id}")))
    {
        return Some(AffectRelation::After);
    }
    Some(AffectRelation::Mentions)
}

fn own_id(text: &str) -> Option<String> {
    if let Some(id) = crate::linked_todo_queue::linked_queue_todo_id(text) {
        return Some(id);
    }
    // A checklist item's own id is its first `[#id]`. Queue rows already
    // resolved above, so a later citation is not treated as the owner.
    let first = text.lines().next().unwrap_or(text);
    if checklist_is_open(first).is_some() {
        return first_bracket_id(first);
    }
    None
}

fn first_bracket_id(text: &str) -> Option<String> {
    let start = text.find("[#")?;
    let rest = &text[start + 2..];
    let end = rest.find(']')?;
    let id = rest[..end].trim().to_ascii_lowercase();
    (!id.is_empty()).then_some(id)
}

fn cited_deleted_ids(text: &str, ids: &[String]) -> Vec<String> {
    let own = own_id(text);
    let mut hits = Vec::new();
    for id in crate::queue_blocked::cited_hash_ids(text) {
        if own.as_deref() == Some(id.as_str()) {
            continue;
        }
        if ids.iter().any(|deleted| deleted == &id) && !hits.contains(&id) {
            hits.push(id);
        }
    }
    hits
}

fn open_item_texts(document: &str) -> Vec<String> {
    let Ok(components) = element::parse(document) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for component in components {
        let body = component.content(document);
        match component.name.as_str() {
            "queue" => {
                let Ok(entries) = document_queue::parse(body) else {
                    continue;
                };
                for entry in entries {
                    if let QueueEntry::Prompt(prompt) = entry {
                        out.push(prompt.text);
                    }
                }
            }
            "backlog" | "icebox" | "pending" | "todo" => out.extend(open_checklist_texts(body)),
            _ => {}
        }
    }
    out
}

fn open_checklist_texts(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for line in body.lines() {
        if let Some(open) = checklist_is_open(line) {
            if let Some(text) = current.take() {
                out.push(text);
            }
            if open {
                current = Some(line.trim().to_string());
            }
            continue;
        }
        if line.trim().is_empty() {
            if let Some(text) = current.take() {
                out.push(text);
            }
            continue;
        }
        if let Some(text) = current.as_mut() {
            text.push('\n');
            text.push_str(line);
        }
    }
    if let Some(text) = current {
        out.push(text);
    }
    out
}

/// `Some(true)` for an open checkbox line (`[ ]`, `[/]`, `[/gate]`),
/// `Some(false)` for a checked one, `None` for every other line.
fn checklist_is_open(line: &str) -> Option<bool> {
    let trimmed = line.trim_start();
    let rest = if let Some(rest) = trimmed.strip_prefix("- ") {
        rest
    } else {
        let (ordinal, rest) = trimmed.split_once(". ")?;
        if ordinal.is_empty() || !ordinal.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        rest
    };
    let rest = rest.trim_start().strip_prefix('[')?;
    if let Some(gate) = rest.strip_prefix('/') {
        return gate.contains(']').then_some(true);
    }
    let mut chars = rest.chars();
    let mark = chars.next()?;
    (chars.next() == Some(']')).then_some(mark != 'x' && mark != 'X')
}

fn document_row_ids(document: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for prompt in document_rows(document) {
        if !response_chrome(&prompt.text) {
            ids.extend(row_ids(&prompt.text));
        }
        // A struck heading folded into a surviving `do` is not its own entry.
        // Its id still counts as present while those lines remain.
        for item in nested_list_items(&prompt.text.lines().collect::<Vec<_>>()) {
            if response_chrome(&item.content) {
                continue;
            }
            ids.extend(row_ids(&item.content));
        }
    }
    ids
}

fn document_row_keys(document: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    for prompt in document_rows(document) {
        keys.insert(row_key(&prompt.text));
        for item in nested_list_items(&prompt.text.lines().collect::<Vec<_>>()) {
            if let Some(work) = struck_work(&item.content) {
                keys.insert(row_key(work));
            }
        }
    }
    keys
}

fn document_rows(document: &str) -> Vec<QueuePrompt> {
    let Ok(components) = element::parse(document) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for component in components
        .into_iter()
        .filter(|component| component.name == "queue")
    {
        let Ok(entries) = document_queue::parse(component.content(document)) else {
            continue;
        };
        for entry in entries {
            if let Some(prompt) = row_prompt(&entry) {
                rows.push(prompt.clone());
            }
        }
    }
    rows
}

fn row_prompt(entry: &QueueEntry) -> Option<&QueuePrompt> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt),
        _ => None,
    }
}

fn row_indent(entry: &QueueEntry) -> Option<usize> {
    row_prompt(entry).map(|prompt| prompt.indent)
}

/// Indent of a list row, including a Freeform response line (`**State:**`).
///
/// Those lines are not prompts, so `QueuePrompt.indent` is absent. Their
/// leading spaces still place them inside the parent tree. A blank or
/// non-indented freeform line stays `None` and ends the subtree.
fn entry_indent(entry: &QueueEntry) -> Option<usize> {
    if let Some(indent) = row_indent(entry) {
        return Some(indent);
    }
    let QueueEntry::Freeform(raw) = entry else {
        return None;
    };
    let line = raw.lines().next()?;
    if line.trim().is_empty() {
        return None;
    }
    Some(line_indent(line))
}

fn line_indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

fn entry_text(entry: &QueueEntry) -> Option<&str> {
    match entry {
        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt.text.as_str()),
        QueueEntry::Freeform(raw) => Some(raw.as_str()),
        _ => None,
    }
}

/// Inner work of a struck row (`### ~~do [#id]~~`, `~~text~~`), or `None`
/// when the row is not strike-wrapped.
fn struck_work(content: &str) -> Option<&str> {
    let content = content
        .trim()
        .strip_prefix("### ")
        .unwrap_or(content.trim());
    let (inner, _) = document_queue::parse_completed_inline_with_note(content)?;
    let inner = inner.trim().strip_prefix("### ").unwrap_or(inner.trim());
    let inner = inner.trim();
    (!inner.is_empty()).then_some(inner)
}

fn row_key(text: &str) -> String {
    crate::queue_claim::claim_identity(text).join_key()
}

fn row_ids(text: &str) -> Vec<String> {
    let normalized = text.lines().next().and_then(struck_work).unwrap_or(text);
    let mut ids = Vec::new();
    if let Some(id) = crate::linked_todo_queue::linked_queue_todo_id(normalized) {
        ids.push(id);
    }
    for source in [normalized, text] {
        if let Some(id) = agent_doc_element_queue::generated_queue_prompt_id(source) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if let Some(id) = agent_doc_element_queue::struck_generated_prompt_id(source) {
            let id = id.to_ascii_lowercase();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

fn response_chrome(text: &str) -> bool {
    let trimmed = text.trim().trim_start_matches('#').trim();
    let lower = trimmed.to_ascii_lowercase();
    [
        "**response",
        "**timestamp:",
        "**state:**",
        "**summary:",
        "**guidance:",
        "**deferred",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn contains_moot_word(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("moot") {
        let at = start + rel;
        let before_ok = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let after = at + 4;
        let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = at + 4;
    }
    false
}

fn one_line(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    const LIMIT: usize = 160;
    if collapsed.chars().count() <= LIMIT {
        return collapsed;
    }
    let truncated = collapsed.chars().take(LIMIT).collect::<String>();
    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(queue: &str, backlog: &str) -> String {
        format!(
            "<!-- agent:backlog -->\n{backlog}<!-- /agent:backlog -->\n\n<!-- agent:run id=\"main\" -->\n{queue}<!-- /agent:run -->\n"
        )
    }

    #[test]
    fn deleting_a_complete_tree_names_blockers_and_the_same_open_id() {
        let baseline = doc(
            "\
- ### ~~do [#shadowbuilds]~~
  - **State:** Complete.
  - **Guidance:** Safe to delete this tree.
- do [#other] (stays open: blocked behind #shadowbuilds) wait for shadow
- do [#keepme] unrelated
- do [#later] after=#shadowbuilds then ship
",
            "\
- [ ] [#shadowbuilds] shadow builds
- [ ] [#keepme] keep
",
        );
        let current = doc(
            "\
- do [#other] (stays open: blocked behind #shadowbuilds) wait for shadow
- do [#keepme] unrelated
- do [#later] after=#shadowbuilds then ship
",
            "\
- [ ] [#shadowbuilds] shadow builds
- [ ] [#keepme] keep
",
        );
        let prompt = render_prompt(&baseline, &current).expect("deleted tree prompts");
        assert!(prompt.contains(DIRECTIVE), "{prompt}");
        assert!(
            prompt.contains("Deleted tree: do [#shadowbuilds]"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Recorded disposition: complete"),
            "{prompt}"
        );
        assert!(prompt.contains("same id still open"), "{prompt}");
        assert!(prompt.contains("shadow builds"), "{prompt}");
        assert!(prompt.contains("- blocker:"), "{prompt}");
        assert!(prompt.contains("wait for shadow"), "{prompt}");
        assert!(prompt.contains("- after:"), "{prompt}");
        assert!(prompt.contains("then ship"), "{prompt}");
        assert!(!prompt.contains("unrelated"), "{prompt}");
        assert!(!prompt.contains("[#keepme] keep"), "{prompt}");
        assert!(render_prompt(&current, &current).is_none());
    }

    #[test]
    fn a_moot_tree_records_moot_and_a_mention() {
        let baseline = doc(
            "\
- ### ~~do [#old]~~
  - the ask is moot
- do [#next] see [#old] before continuing
",
            "",
        );
        let current = doc("- do [#next] see [#old] before continuing\n", "");
        let prompt = render_prompt(&baseline, &current).expect("moot tree");
        assert!(prompt.contains("Recorded disposition: moot"), "{prompt}");
        assert!(prompt.contains("- mentions:"), "{prompt}");
        assert!(prompt.contains("see [#old]"), "{prompt}");
    }

    #[test]
    fn a_child_that_remains_is_not_a_deleted_tree() {
        let baseline = doc(
            "\
- ### ~~do [#parent]~~
  - do [#child] still here
",
            "",
        );
        let current = doc("- do [#child] still here\n", "");
        assert!(
            render_prompt(&baseline, &current).is_none(),
            "a remaining id-bearing child means the tree was not deleted"
        );
    }

    #[test]
    fn only_the_outermost_deleted_tree_is_prompted() {
        let baseline = doc(
            "\
- ### ~~do [#parent]~~
  - ~~do [#child]~~
    - **State:** Complete.
",
            "",
        );
        let current = doc("- do [#other]\n", "");
        let prompt = render_prompt(&baseline, &current).expect("outer tree");
        assert_eq!(prompt.matches("Deleted tree:").count(), 1, "{prompt}");
        assert!(prompt.contains("do [#parent]"), "{prompt}");
        assert!(!prompt.contains("Deleted tree: do [#child]"), "{prompt}");
    }

    #[test]
    fn a_struck_child_tree_prompts_when_its_parent_stays() {
        let baseline = doc(
            "\
- do [#parent] still open
  - ### ~~do [#child]~~
    - **State:** Complete.
",
            "",
        );
        let current = doc("- do [#parent] still open\n", "");
        let prompt = render_prompt(&baseline, &current).expect("child tree");
        assert!(prompt.contains("Deleted tree: do [#child]"), "{prompt}");
        assert!(
            prompt.contains("Recorded disposition: complete"),
            "{prompt}"
        );
        assert!(!prompt.contains("Deleted tree: do [#parent]"), "{prompt}");
    }

    #[test]
    fn a_struck_child_that_stays_under_its_parent_does_not_prompt() {
        let document = doc(
            "\
- do [#parent] still open
  - ### ~~do [#child]~~
    - **State:** Complete.
- do [#other] (stays open: blocked behind #child) wait
",
            "",
        );
        assert!(
            render_prompt(&document, &document).is_none(),
            "a folded struck child that is still in the document is not a deletion"
        );
    }

    #[test]
    fn contradictory_complete_and_moot_stays_unrecorded() {
        let baseline = doc(
            "\
- ### ~~do [#mixed]~~
  - **State:** Complete.
  - later note: this became moot
",
            "",
        );
        let current = doc("", "");
        let prompt = render_prompt(&baseline, &current).expect("mixed");
        assert!(prompt.contains("not recorded"), "{prompt}");
    }
}
