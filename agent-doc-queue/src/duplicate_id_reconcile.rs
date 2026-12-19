//! Binary-owned repair of one queue id shared by several runnable rows.
//!
//! Preflight queue maintenance used to only *diagnose* a queue id that names
//! more than one live executable row (`queue_prompt_identity_duplicate`, the
//! `> **Duplicate #id · N of M:** … ▫️` projection) and leave the operator to
//! delete a copy or rename one. Claim fencing admits only one occurrence of an
//! id, so the other copy could never run and never close.
//!
//! [`reconcile`] repairs the shapes the binary can decide on its own, on the
//! editor-authoritative cut, before stable-id admission:
//!
//! - **Same work.** Copies of a *generated* `[#q-…]` id at the same place (same queue component, same
//!   ancestor path) whose work text is identical once binary-owned projection
//!   is removed collapse to one row. The copy that carries claim or lifecycle
//!   state stays (an owner annotation beats a lifecycle marker, which beats a
//!   bare row; ties keep the earliest). The keeper keeps its bytes and its id,
//!   so a claim, follow-up lineage or todo/backlog link that names the id
//!   still resolves to it. A generated id is minted once per row, so two
//!   rows sharing it with the same work are one row copied. Identical copies
//!   of an *authored* id (`do [#alpha]` twice) are the operator's own repeat
//!   of a tracked item and stay; claim fencing runs them one at a time. In
//!   the selected queue, convergence runs first and marks a lawful repeat
//!   with distinct `⟦effect:N⟧` ordinals, which makes the copies different
//!   work (below) rather than a collapse.
//! - **Different work.** When a *generated* `[#q-…]` id names rows with
//!   different work, the copy that owns the id keeps it: the copy a live
//!   ledger claim holds, else the copy that shows an owner annotation, else
//!   the earliest. Every other copy gets a fresh, deterministic `[#q-…]`. A
//!   copy whose id is its trailing generated annotation has that annotation
//!   replaced; a copy whose id only appears inside its prose (a reference to
//!   another row, such as `awaiting re-review [#q-…])`) gets its own trailing
//!   id, and the reference text is kept byte for byte.
//!
//! Anything else is left unchanged and reported as unresolved, so the existing
//! duplicate diagnostic still asks the operator: two copies held by different
//! claims, a live claim that no copy can be matched to, conflicting lifecycle
//! projections on identical copies, or an operator-authored semantic id (such
//! as `do [#build]`) that names rows with different work. An authored id is
//! the operator's link to a tracked item, so the binary never mints a
//! replacement for it.
//!
//! The function is pure. Persistence is the caller's queue-maintenance
//! compare-and-swap; no claim is transferred, because the claimed copy always
//! keeps the id.

use std::collections::{BTreeMap, HashSet};

use agent_doc_markdown_ast::mutations::MutationItemNode;

use crate::prompt_identity::{
    executable_queue_nodes, identified_queue_nodes, node_id, prompt_id_insertion_offset,
    queue_ancestor_paths, source_indent, strip_duplicate_directive_diagnostics,
};

const GENERATED_ID_PREFIX: &str = "q-";

/// A live, dispatch-blocking claim from the durable ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldClaimEvidence {
    /// The claimed row's marker-free text, as the ledger recorded it.
    pub item_text: String,
    pub owner: String,
    pub generation: u64,
}

/// One repair [`reconcile`] applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuplicateIdRepair {
    /// A copy with the same work as the keeper was removed.
    Collapsed {
        id: String,
        removed_text: String,
        kept_text: String,
    },
    /// A copy with different work received a fresh generated id.
    Reminted {
        old_id: String,
        new_id: String,
        source_text: String,
        target_text: String,
    },
}

/// A shared id the binary could not decide; the duplicate diagnostic stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedDuplicateId {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateIdReconciliation {
    /// The repaired cut, or the input unchanged when nothing was repaired.
    pub content: String,
    pub repairs: Vec<DuplicateIdRepair>,
    pub unresolved: Vec<UnresolvedDuplicateId>,
}

struct Copy {
    node: MutationItemNode,
    /// Queue component occurrence plus ancestor path: "the same place".
    place: String,
    /// Queue component occurrence alone.
    component: String,
    /// Work text with binary-owned projection removed.
    work: String,
    /// The leading binary-owned projection (lifecycle marker, owner).
    projection: String,
    owner: Option<(String, u64)>,
    /// Whole-line byte range of the row, newline included.
    line_range: std::ops::Range<usize>,
    /// The row is one line and nothing nests beneath it, so removing it
    /// removes no other content.
    removable: bool,
}

impl Copy {
    fn state_rank(&self) -> u8 {
        if self.owner.is_some() {
            2
        } else if self.projection.is_empty() {
            0
        } else {
            1
        }
    }
}

/// Repair every queue id that names more than one runnable row where the
/// binary can decide the outcome (see the module docs).
pub fn reconcile(
    content: &str,
    document_id: &str,
    held: &[HeldClaimEvidence],
) -> DuplicateIdReconciliation {
    let unchanged = |unresolved| DuplicateIdReconciliation {
        content: content.to_string(),
        repairs: Vec::new(),
        unresolved,
    };
    // The display-only duplicate diagnostics are projection, never content
    // to keep or compare; prompt identity re-projects any that remain.
    let stripped = strip_duplicate_directive_diagnostics(content);
    let cut = stripped.as_str();

    let mut families = BTreeMap::<String, Vec<MutationItemNode>>::new();
    for node in executable_queue_nodes(cut) {
        if let Some(id) = node_id(&node) {
            families
                .entry(id.to_ascii_lowercase())
                .or_default()
                .push(node);
        }
    }
    families.retain(|_, nodes| nodes.len() > 1);
    if families.is_empty() {
        return unchanged(Vec::new());
    }

    let ancestors = queue_ancestor_paths(cut);
    let mut owned_ids: HashSet<String> = identified_queue_nodes(cut)
        .iter()
        .filter_map(node_id)
        .map(|id| id.to_ascii_lowercase())
        .collect();

    let mut removals = Vec::<std::ops::Range<usize>>::new();
    // (offset range to replace, replacement text)
    let mut edits = Vec::<(std::ops::Range<usize>, String)>::new();
    let mut repairs = Vec::new();
    let mut unresolved = Vec::new();
    let mut expected_ids = Vec::<String>::new();

    for (id, nodes) in families {
        let copies = nodes
            .into_iter()
            .map(|node| copy_of(cut, node, &ancestors))
            .collect::<Vec<_>>();
        match plan_family(&id, &copies, held) {
            Err(reason) => unresolved.push(UnresolvedDuplicateId { id, reason }),
            Ok(plan) => {
                for (drop, keep) in plan.collapse {
                    removals.push(copies[drop].line_range.clone());
                    repairs.push(DuplicateIdRepair::Collapsed {
                        id: id.clone(),
                        removed_text: copies[drop].node.item.text.clone(),
                        kept_text: copies[keep].node.item.text.clone(),
                    });
                }
                for index in plan.remint {
                    let copy = &copies[index];
                    let new_id = fresh_id(document_id, cut, copy, &id, &owned_ids);
                    let Some((range, replacement)) = remint_edit(cut, copy, &id, &new_id) else {
                        unresolved.push(UnresolvedDuplicateId {
                            id: id.clone(),
                            reason: format!(
                                "copy at {} could not be given a fresh id safely",
                                copy.node.node_key
                            ),
                        });
                        continue;
                    };
                    owned_ids.insert(new_id.clone());
                    expected_ids.push(new_id.clone());
                    let source_text = copy.node.item.work_text().trim().to_string();
                    let mut line = cut[copy.line_range.clone()].to_string();
                    let relative =
                        range.start - copy.line_range.start..range.end - copy.line_range.start;
                    line.replace_range(relative, &replacement);
                    edits.push((range, replacement));
                    repairs.push(DuplicateIdRepair::Reminted {
                        old_id: id.clone(),
                        new_id,
                        source_text,
                        target_text: line.trim_end_matches(['\n', '\r']).trim().to_string(),
                    });
                }
            }
        }
    }

    if repairs.is_empty() {
        return unchanged(unresolved);
    }

    let mut changes = removals
        .into_iter()
        .map(|range| (range, String::new()))
        .chain(edits)
        .collect::<Vec<_>>();
    changes.sort_by_key(|(range, _)| range.start);
    if changes
        .windows(2)
        .any(|pair| pair[0].0.end > pair[1].0.start)
    {
        unresolved.push(UnresolvedDuplicateId {
            id: String::new(),
            reason: "planned duplicate-id repairs overlap; nothing was changed".to_string(),
        });
        return unchanged(unresolved);
    }
    let mut repaired = cut.to_string();
    for (range, replacement) in changes.into_iter().rev() {
        repaired.replace_range(range, &replacement);
    }

    // Prove the repair: every fresh id names exactly one runnable row.
    let after = executable_queue_nodes(&repaired)
        .iter()
        .filter_map(node_id)
        .map(|id| id.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if expected_ids
        .iter()
        .any(|id| after.iter().filter(|seen| *seen == id).count() != 1)
    {
        unresolved.push(UnresolvedDuplicateId {
            id: String::new(),
            reason: "a fresh id did not become its row's identity; nothing was changed".to_string(),
        });
        return unchanged(unresolved);
    }

    DuplicateIdReconciliation {
        content: repaired,
        repairs,
        unresolved,
    }
}

#[derive(Default)]
struct FamilyPlan {
    /// (copy to remove, copy it duplicates)
    collapse: Vec<(usize, usize)>,
    /// Copies that receive a fresh generated id.
    remint: Vec<usize>,
}

fn plan_family(
    id: &str,
    copies: &[Copy],
    held: &[HeldClaimEvidence],
) -> Result<FamilyPlan, String> {
    // Distinct claims shown on the copies.
    let shown_owners = copies
        .iter()
        .filter_map(|copy| copy.owner.clone())
        .collect::<HashSet<_>>();
    if shown_owners.len() > 1 {
        return Err("copies show different claims".to_string());
    }

    // Live ledger claims on this id, located by their work text.
    let held_works = held
        .iter()
        .filter(|claim| {
            agent_doc_element_queue::queue_prompt_stable_id(&claim.item_text)
                .is_some_and(|claimed| claimed.eq_ignore_ascii_case(id))
        })
        .map(|claim| work_key(&claim.item_text))
        .collect::<HashSet<_>>();
    for work in &held_works {
        if !copies.iter().any(|copy| &copy.work == work) {
            return Err(
                "a live claim on this id matches no copy, so the claimed copy is unknown"
                    .to_string(),
            );
        }
    }

    // Lifecycle projection paints a claim onto the rows it holds. Until it
    // has, the ledger cannot say which copy a worker is bound to.
    if !held_works.is_empty() && shown_owners.is_empty() {
        return Err("a live claim on this id is not yet projected onto a copy".to_string());
    }

    // Group copies that are the same work at the same place.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, copy) in copies.iter().enumerate() {
        match groups.iter_mut().find(|group| {
            let first = &copies[group[0]];
            first.place == copy.place && first.work == copy.work
        }) {
            Some(group) => group.push(index),
            None => groups.push(vec![index]),
        }
    }

    // An authored id is the operator's link to a tracked item. Identical
    // copies of it are the operator's own repeat, which claim fencing runs one
    // at a time; only a generated id, minted once per row, proves a copy.
    if !id.starts_with(GENERATED_ID_PREFIX) && groups.len() == 1 {
        return Ok(FamilyPlan::default());
    }

    let mut plan = FamilyPlan::default();
    // Each group's surviving copies after the collapse.
    let mut survivors: Vec<Vec<usize>> = Vec::new();
    for group in &groups {
        if group.len() == 1 {
            survivors.push(group.clone());
            continue;
        }
        if !id.starts_with(GENERATED_ID_PREFIX) {
            survivors.push(group.clone());
            continue;
        }
        let projections = group
            .iter()
            .map(|index| copies[*index].projection.as_str())
            .filter(|projection| !projection.is_empty())
            .collect::<HashSet<_>>();
        if projections.len() > 1 {
            return Err("identical copies carry conflicting lifecycle projections".to_string());
        }
        let keeper = *group
            .iter()
            .max_by_key(|index| {
                let copy = &copies[**index];
                (
                    copy.state_rank(),
                    std::cmp::Reverse(copy.node.item.start_byte),
                )
            })
            .expect("group is non-empty");
        let mut kept = vec![keeper];
        for index in group {
            if *index == keeper {
                continue;
            }
            if copies[*index].removable {
                plan.collapse.push((*index, keeper));
            } else {
                kept.push(*index);
            }
        }
        kept.sort_by_key(|index| copies[*index].node.item.start_byte);
        survivors.push(kept);
    }

    let remaining = survivors.iter().map(Vec::len).sum::<usize>();
    if remaining <= 1 {
        return Ok(plan);
    }
    if !id.starts_with(GENERATED_ID_PREFIX) {
        return Err(
            "an authored id names rows with different work; the binary never renames an authored id"
                .to_string(),
        );
    }

    // The same work in two queue components is a mirror of one identity
    // (`#queuemirrormarkers`), not two pieces of work: a fresh id would
    // split it into two dispatchable rows.
    let survivor_copies = survivors.iter().flatten().copied().collect::<Vec<_>>();
    if survivor_copies.iter().enumerate().any(|(at, left)| {
        survivor_copies[at + 1..].iter().any(|right| {
            copies[*left].work == copies[*right].work
                && copies[*left].component != copies[*right].component
        })
    }) {
        return Err(
            "the same work is mirrored in more than one queue; left to `queue prune-duplicates`"
                .to_string(),
        );
    }

    // The copy that owns the id keeps it.
    let held_copies = survivors
        .iter()
        .flatten()
        .copied()
        .filter(|index| held_works.contains(&copies[*index].work))
        .collect::<Vec<_>>();
    let owner_copies = survivors
        .iter()
        .flatten()
        .copied()
        .filter(|index| copies[*index].owner.is_some())
        .collect::<Vec<_>>();
    let keeper = match (held_copies.as_slice(), owner_copies.as_slice()) {
        ([one], shown) if shown.iter().all(|index| index == one) => *one,
        ([], []) => survivors
            .iter()
            .flatten()
            .copied()
            .min_by_key(|index| copies[*index].node.item.start_byte)
            .expect("survivors are non-empty"),
        ([], [one]) => *one,
        _ => {
            return Err(
                "more than one copy holds or shows a claim, so the owner of the id is unknown"
                    .to_string(),
            );
        }
    };
    plan.remint = survivors
        .iter()
        .flatten()
        .copied()
        .filter(|index| *index != keeper)
        .collect();
    plan.remint
        .sort_by_key(|index| copies[*index].node.item.start_byte);
    Ok(plan)
}

fn copy_of(
    content: &str,
    node: MutationItemNode,
    ancestors: &std::collections::HashMap<String, String>,
) -> Copy {
    let text = node.item.text.as_str();
    let work_raw = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    let projection = text[..text.len() - work_raw.len()].trim().to_string();
    let owner = agent_doc_document::queue_projection::owner_projection(text)
        .map(|owner| (owner.owner, owner.generation));
    let component = node.node_key.split(':').nth(1).unwrap_or("").to_string();
    let place = format!(
        "{component}\n{}",
        ancestors
            .get(&node.node_key)
            .map(String::as_str)
            .unwrap_or("")
    );
    let line_start = content[..node.item.start_byte]
        .rfind('\n')
        .map_or(0, |at| at + 1);
    let end = node
        .item
        .end_byte
        .clamp(node.item.start_byte, content.len());
    let line_end = if content[..end].ends_with('\n') {
        end
    } else {
        content[end..]
            .find('\n')
            .map_or(content.len(), |at| end + at + 1)
    };
    let single_line = !content[node.item.start_byte..end.min(content.len())]
        .trim_end()
        .contains('\n');
    let indent = source_indent(content, node.item.start_byte);
    let nothing_nested = content[line_end..]
        .lines()
        .find(|line| !line.trim().is_empty())
        .is_none_or(|next| {
            next.chars()
                .take_while(|ch| *ch == ' ' || *ch == '\t')
                .map(|ch| if ch == '\t' { 4 } else { 1 })
                .sum::<usize>()
                <= indent
        });
    let removable = single_line && nothing_nested && !sole_item_child(content, &node);
    Copy {
        work: work_key(text),
        projection,
        owner,
        place,
        component,
        line_range: line_start..line_end,
        removable,
        node,
    }
}

/// Whether `node` is the only item under its parent row. Removing it would
/// turn the parent label into a runnable leaf.
fn sole_item_child(content: &str, node: &MutationItemNode) -> bool {
    let nodes = crate::derived_memo::queue_item_nodes(content);
    let component = |key: &str| key.split(':').nth(1).map(str::to_string);
    let siblings = nodes
        .iter()
        .filter(|other| component(&other.node_key) == component(&node.node_key))
        .collect::<Vec<_>>();
    let Some(at) = siblings
        .iter()
        .position(|other| other.item.start_byte == node.item.start_byte)
    else {
        return false;
    };
    let indent = source_indent(content, node.item.start_byte);
    let Some(parent) = siblings[..at]
        .iter()
        .rposition(|other| source_indent(content, other.item.start_byte) < indent)
    else {
        return false;
    };
    let parent_indent = source_indent(content, siblings[parent].item.start_byte);
    siblings[parent + 1..]
        .iter()
        .take_while(|other| source_indent(content, other.item.start_byte) > parent_indent)
        .count()
        == 1
}

/// Work identity for comparing copies: binary-owned projection, the heading
/// marker, priority pins and the trailing generated id are not work. A
/// `⟦effect:N⟧` ordinal is kept: it marks a deliberate repeat.
fn work_key(text: &str) -> String {
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text).trim();
    let work = work.strip_prefix("### ").unwrap_or(work);
    let work = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(work);
    let work = agent_doc_element_queue::strip_priority_markers(work.trim());
    agent_doc_element_queue::normalize_multiline_dedup_text(work.trim())
}

/// A deterministic generated id no row or text in this cut already uses.
fn fresh_id(
    document_id: &str,
    content: &str,
    copy: &Copy,
    old_id: &str,
    owned: &HashSet<String>,
) -> String {
    let seed = format!(
        "{document_id}\n{}\n{}\n{}\nduplicate-of:{old_id}",
        copy.node.node_key, copy.place, copy.work
    );
    let lower = content.to_ascii_lowercase();
    let mut probe = 0usize;
    loop {
        let candidate_seed = if probe == 0 {
            seed.clone()
        } else {
            format!("{seed}\nidentity-probe:{probe}")
        };
        let id = format!(
            "{GENERATED_ID_PREFIX}{}",
            agent_doc_hash::short_content_hash(&candidate_seed)
        );
        if !owned.contains(&id) && !lower.contains(&format!("#{id}")) {
            return id;
        }
        probe += 1;
    }
}

/// The byte range and replacement that gives `copy` the fresh id: replace its
/// trailing generated annotation, or append a trailing id when the shared id
/// only appears inside its prose.
fn remint_edit(
    content: &str,
    copy: &Copy,
    old_id: &str,
    new_id: &str,
) -> Option<(std::ops::Range<usize>, String)> {
    let trailing = agent_doc_element_queue::generated_queue_prompt_id(copy.node.item.work_text())
        .is_some_and(|id| id.eq_ignore_ascii_case(old_id));
    if trailing {
        let first_line_end = content[copy.node.item.start_byte..]
            .find('\n')
            .map_or(content.len(), |at| copy.node.item.start_byte + at);
        let line = &content[copy.node.item.start_byte..first_line_end];
        let token = format!("[#{old_id}]");
        let at = line.to_ascii_lowercase().rfind(&token)?;
        let start = copy.node.item.start_byte + at;
        return Some((start..start + token.len(), format!("[#{new_id}]")));
    }
    let offset = prompt_id_insertion_offset(content, &copy.node)?;
    Some((offset..offset, format!(" [#{new_id}]")))
}

/// Give a row a queue command just wrote its own generated id
/// when its identity token is a generated `[#q-…]` another live row already
/// owns.
///
/// A coordinator that pastes an existing row's trailing `[#q-…]` into new row
/// text (`queue add`, `queue follow-up`, `queue edit --text`, a hand-back
/// action item report-complete queues) made the new row read as that id. Two
/// rows then share one generated id; once each is claimed by a different
/// worker, [`reconcile`] cannot tell which copy owns it and leaves both, and
/// `queue claim --refresh` fails on the second copy. Refusing the write
/// would drop a worker's hand-back, and a trailing id is also how a row
/// legitimately cites the row it follows up (`re-run CI on [#q-x]`), so the
/// write is kept and the new row is re-minted instead: a fresh deterministic
/// `[#q-…]` is appended as its own trailing identity, and the cited id stays
/// in its text, byte for byte, as a reference. A row whose cited id sits
/// inside its prose (`follow-up on [#q-x] please`) gets its own trailing id
/// the same way.
///
/// `before` is the cut the command planned from and `after` its successor.
/// A row of `after` is *new* when no live row of `before` with the same id
/// has the same work text, and a second copy of a live row's work (a mirror
/// or a repeat) is never treated as new. Rows that pre-existed keep their
/// bytes. When a
/// pre-existing row still holds the id, every new row with it is re-minted;
/// when none does (the command rewrote the owner's own text), the first new
/// row keeps the id and later ones are re-minted. `released` names ids the
/// command took off the edited row (`queue edit --text` dropping its own
/// `[#q-…]`); the first re-mint reuses one such id when nothing in `after`
/// still names it, so the edited row keeps its lineage. Authored ids
/// (`do [#alpha]`) are never touched. The function is pure.
pub fn remint_borrowed_ids(
    before: &str,
    after: &str,
    document_id: &str,
    released: &[String],
) -> DuplicateIdReconciliation {
    let unchanged = |unresolved| DuplicateIdReconciliation {
        content: after.to_string(),
        repairs: Vec::new(),
        unresolved,
    };
    let live_generated = |content: &str| {
        let mut ids = BTreeMap::<String, Vec<MutationItemNode>>::new();
        for node in identified_queue_nodes(content) {
            if node.item.struck {
                continue;
            }
            let Some(id) = node_id(&node).map(|id| id.to_ascii_lowercase()) else {
                continue;
            };
            if id.starts_with(GENERATED_ID_PREFIX) {
                ids.entry(id).or_default().push(node);
            }
        }
        ids
    };
    let before_cut = strip_duplicate_directive_diagnostics(before);
    let before_ids = live_generated(&before_cut);
    let after_ids = live_generated(after);
    let executable = executable_queue_nodes(after)
        .into_iter()
        .map(|node| node.item.start_byte)
        .collect::<HashSet<_>>();

    let mut remint = Vec::<(String, MutationItemNode)>::new();
    for (id, nodes) in &after_ids {
        let mut held = before_ids
            .get(id)
            .map(|nodes| {
                nodes
                    .iter()
                    .map(|node| work_key(&node.item.text))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let before_works = held.iter().cloned().collect::<HashSet<_>>();
        let mut survivors = 0usize;
        let mut fresh = Vec::new();
        for node in nodes {
            let work = work_key(&node.item.text);
            if let Some(at) = held.iter().position(|seen| *seen == work) {
                held.swap_remove(at);
                survivors += 1;
            } else if before_works.contains(&work) {
                // Another copy of work a live row already holds is a mirror
                // or a repeat, never a borrowed id: [`reconcile`] and
                // `queue prune-duplicates` own those shapes.
                survivors += 1;
            } else {
                fresh.push(node);
            }
        }
        let keep_first = survivors == 0;
        for (at, node) in fresh.into_iter().enumerate() {
            if keep_first && at == 0 {
                continue;
            }
            if executable.contains(&node.item.start_byte) {
                remint.push((id.clone(), node.clone()));
            }
        }
    }
    if remint.is_empty() {
        return unchanged(Vec::new());
    }

    let ancestors = queue_ancestor_paths(after);
    let mut owned: HashSet<String> = identified_queue_nodes(after)
        .iter()
        .filter_map(node_id)
        .map(|id| id.to_ascii_lowercase())
        .collect();
    let lower = after.to_ascii_lowercase();
    let mut released = released
        .iter()
        .map(|id| id.trim().trim_start_matches("[#").trim_start_matches('#'))
        .map(|id| id.trim_end_matches(']').to_ascii_lowercase())
        .filter(|id| {
            id.starts_with(GENERATED_ID_PREFIX)
                && !owned.contains(id)
                && !lower.contains(&format!("#{id}"))
        })
        .collect::<Vec<_>>();
    let mut insertions = Vec::<(usize, String)>::new();
    let mut repairs = Vec::new();
    let mut unresolved = Vec::new();
    let mut expected_ids = Vec::new();
    for (old_id, node) in remint {
        let Some(offset) = prompt_id_insertion_offset(after, &node) else {
            unresolved.push(UnresolvedDuplicateId {
                id: old_id,
                reason: format!(
                    "row at {} could not be given its own id safely",
                    node.node_key
                ),
            });
            continue;
        };
        let new_id = if released.is_empty() {
            let copy = copy_of(after, node.clone(), &ancestors);
            fresh_id(
                document_id,
                after,
                &copy,
                &format!("borrowed:{old_id}"),
                &owned,
            )
        } else {
            released.remove(0)
        };
        owned.insert(new_id.clone());
        expected_ids.push(new_id.clone());
        let source_text = node.item.work_text().trim().to_string();
        insertions.push((offset, format!(" [#{new_id}]")));
        repairs.push(DuplicateIdRepair::Reminted {
            old_id,
            target_text: crate::prompt_identity::prompt_text_with_id(&source_text, &new_id),
            source_text,
            new_id,
        });
    }
    if repairs.is_empty() {
        return unchanged(unresolved);
    }
    insertions.sort_by_key(|(offset, _)| *offset);
    let mut repaired = after.to_string();
    for (offset, annotation) in insertions.into_iter().rev() {
        repaired.insert_str(offset, &annotation);
    }

    // Prove the repair: every fresh id names exactly one runnable row.
    let ids = executable_queue_nodes(&repaired)
        .iter()
        .filter_map(node_id)
        .map(|id| id.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if expected_ids
        .iter()
        .any(|id| ids.iter().filter(|seen| *seen == id).count() != 1)
    {
        unresolved.push(UnresolvedDuplicateId {
            id: String::new(),
            reason: "a fresh id did not become its row's identity; nothing was changed".to_string(),
        });
        return unchanged(unresolved);
    }
    DuplicateIdReconciliation {
        content: repaired,
        repairs,
        unresolved,
    }
}

#[cfg(test)]
#[path = "duplicate_id_reconcile_tests.rs"]
mod tests;
