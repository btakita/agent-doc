//! Test oracle: the tree-backed merge exactly as it was before
//! [`decompose`](super::decompose) split the text directly (cad1afcaac).
//!
//! It parses each side into a `LosslessTreeCrdt` and reads the text back. It is
//! deliberately self-contained, including its own copy of the tiling, so a change
//! to the production tiling cannot change the oracle with it. Do not "fix" or
//! deduplicate it: its only job is to be the old behavior.
use agent_doc_markdown_ast::overlay::{Component, components};
use lazily::{LeafKind, LosslessTreeCrdt, NodeSeed, TreeNodeId};

fn leaf(kind: LeafKind, text: &str) -> NodeSeed {
    NodeSeed::Leaf {
        kind,
        text: text.to_string(),
    }
}

fn element(kind: &str) -> NodeSeed {
    NodeSeed::Element {
        kind: kind.to_string(),
    }
}

fn append(
    tree: &mut LosslessTreeCrdt,
    parent: TreeNodeId,
    after: Option<TreeNodeId>,
    seed: NodeSeed,
) -> TreeNodeId {
    tree.create_node(parent, after, seed)
        .expect("create_node under a live parent")
}

pub(super) fn parse(doc: &str) -> LosslessTreeCrdt {
    let mut tree = LosslessTreeCrdt::new(1);
    let root = TreeNodeId::ROOT;
    let mut prev: Option<TreeNodeId> = None;

    let mut comps = components(doc);
    comps.sort_by_key(|c| c.start_byte);

    let len = doc.len();
    let mut cursor = 0usize;
    for comp in &comps {
        // Skip overlapping / nested / invalid spans so the tiling stays a strict
        // partition (a nested component's bytes are already inside its parent's
        // Raw inner leaf).
        if comp.start_byte < cursor || comp.end_byte > len || comp.start_byte >= comp.end_byte {
            continue;
        }
        if comp.start_byte > cursor {
            prev = Some(emit_gap(
                &mut tree,
                root,
                prev,
                &doc[cursor..comp.start_byte],
                cursor == 0,
            ));
        }
        prev = Some(emit_component(
            &mut tree,
            root,
            prev,
            comp,
            &doc[comp.start_byte..comp.end_byte],
        ));
        cursor = comp.end_byte;
    }
    if cursor < len {
        prev = Some(emit_gap(
            &mut tree,
            root,
            prev,
            &doc[cursor..len],
            cursor == 0,
        ));
    }
    let _ = prev;
    tree
}

fn emit_gap(
    tree: &mut LosslessTreeCrdt,
    parent: TreeNodeId,
    prev: Option<TreeNodeId>,
    text: &str,
    at_start: bool,
) -> TreeNodeId {
    if !text.is_empty() && text.chars().all(char::is_whitespace) {
        return append(tree, parent, prev, leaf(LeafKind::Trivia, text));
    }
    if at_start && text.trim_start().starts_with("---") {
        let fm = append(tree, parent, prev, element("frontmatter"));
        append(tree, fm, None, leaf(LeafKind::Raw, text));
        return fm;
    }
    append(tree, parent, prev, leaf(LeafKind::Raw, text))
}

fn emit_component(
    tree: &mut LosslessTreeCrdt,
    parent: TreeNodeId,
    prev: Option<TreeNodeId>,
    comp: &Component,
    text: &str,
) -> TreeNodeId {
    let el = append(tree, parent, prev, element(&comp.name));
    match marker_split(text) {
        Some((open, inner, close)) => {
            let mut cprev = append(tree, el, None, leaf(LeafKind::Token, open));
            if !inner.is_empty() {
                cprev = append(tree, el, Some(cprev), leaf(LeafKind::Raw, inner));
            }
            append(tree, el, Some(cprev), leaf(LeafKind::Token, close));
        }
        None => {
            append(tree, el, None, leaf(LeafKind::Raw, text));
        }
    }
    el
}

fn marker_split(text: &str) -> Option<(&str, &str, &str)> {
    if !text.starts_with("<!--") {
        return None;
    }
    // End of the open marker: through `-->`, plus a trailing newline if present.
    let open_end0 = text.find("-->")? + 3;
    let open_end = if text[open_end0..].starts_with('\n') {
        open_end0 + 1
    } else {
        open_end0
    };
    // Start of the close marker: the last `<!--` in the span.
    let close_start = text.rfind("<!--")?;
    if close_start < open_end || !text[close_start..].contains("-->") {
        return None;
    }
    Some((
        &text[..open_end],
        &text[open_end..close_start],
        &text[close_start..],
    ))
}

fn render_node(tree: &LosslessTreeCrdt, node: TreeNodeId) -> String {
    if let Ok(text) = tree.leaf_text(node) {
        return text;
    }
    tree.children(node)
        .into_iter()
        .map(|c| render_node(tree, c))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Struct {
    Lit(String),
    Comp {
        name: String,
        open: String,
        close: String,
    },
}

pub(super) fn decompose(doc: &str) -> Option<(Vec<Struct>, Vec<String>)> {
    let tree = parse(doc);
    let mut structure = Vec::new();
    let mut bodies = Vec::new();
    for child in tree.children(TreeNodeId::ROOT) {
        match tree.element_kind(child) {
            // `frontmatter` is framing, not a mergeable agent component: treat its
            // whole subtree as an opaque literal so a frontmatter change fails the
            // frame-compatibility check and falls back to the legacy merge.
            Some(kind) if kind != "frontmatter" => {
                let kids = tree.children(child);
                let open = *kids.first()?;
                let close = *kids.last()?;
                if tree.leaf_kind(open) != Some(LeafKind::Token)
                    || tree.leaf_kind(close) != Some(LeafKind::Token)
                {
                    return None;
                }
                let body = kids
                    .iter()
                    .copied()
                    .find(|&k| tree.leaf_kind(k) == Some(LeafKind::Raw))
                    .map(|k| tree.leaf_text(k).unwrap_or_default())
                    .unwrap_or_default();
                structure.push(Struct::Comp {
                    name: kind.to_string(),
                    open: tree.leaf_text(open).ok()?,
                    close: tree.leaf_text(close).ok()?,
                });
                bodies.push(body);
            }
            _ => structure.push(Struct::Lit(render_node(&tree, child))),
        }
    }
    Some((structure, bodies))
}

pub(super) fn merge_via_lossless_tree(base: &str, ours: &str, theirs: &str) -> Option<String> {
    if ours == theirs {
        return Some(ours.to_string());
    }
    let (base_struct, base_bodies) = decompose(base)?;
    let (ours_struct, ours_bodies) = decompose(ours)?;
    let (theirs_struct, theirs_bodies) = decompose(theirs)?;
    // Framing (literals + markers + component order) must be identical on all three
    // sides; only component bodies may differ. Anything else → legacy merge.
    if base_struct != ours_struct || base_struct != theirs_struct {
        return None;
    }
    debug_assert_eq!(base_bodies.len(), ours_bodies.len());
    debug_assert_eq!(base_bodies.len(), theirs_bodies.len());
    let mut merged_bodies = Vec::with_capacity(base_bodies.len());
    for ((b, o), t) in base_bodies.iter().zip(&ours_bodies).zip(&theirs_bodies) {
        let merged = if o == b {
            t
        } else if t == b || o == t {
            // theirs unchanged, or both sides made the identical edit.
            o
        } else {
            return None; // genuine conflict — let the legacy CRDT resolve it
        };
        merged_bodies.push(merged.clone());
    }
    // Reconstruct from the shared framing with the merged bodies.
    let mut out = String::new();
    let mut ci = 0;
    for item in &base_struct {
        match item {
            Struct::Lit(text) => out.push_str(text),
            Struct::Comp { open, close, .. } => {
                out.push_str(open);
                out.push_str(&merged_bodies[ci]);
                out.push_str(close);
                ci += 1;
            }
        }
    }
    Some(out)
}
