//! Pure merge policy functions for agent-doc documents.
//!
//! This crate is the realtime merge boundary: it accepts document strings and
//! returns merge plans. It does not read or write files, open IPC sockets, inspect
//! editor state, mutate snapshots, or commit changes. Turn lifecycle and realtime
//! scheduling crates own those responsibilities.

pub mod captured_splice;
pub mod captured_splice_request;
pub mod conflict_reconcile;
pub mod conflict_render;
pub mod ownership;

pub mod crdt;
pub mod crdt_sync;
pub mod document_cell;
pub mod document_cell_merge;
pub mod document_replay;
pub mod exchange_node_merge;
pub mod exchange_seqcrdt;
pub mod first_load;
pub mod frontmatter_crdt;
pub mod queue_seqcrdt;
pub mod repair_proof;
pub mod response_cell;
pub mod revision_twin;
pub mod salient_response;

pub use document_cell::{
    CellConflict, CellMergeOutcome, ConflictKind, ConflictPolicy, component_conflict_policy,
    merge_3way as cell_merge_3way,
};
pub use frontmatter_crdt::merge_contents_crdt;

/// Re-exports of the lossless-tree durable projection surface (`#lzlosstree`), so
/// the root crate's FFI layer — which already depends on `agent-doc-merge` but not
/// on `agent-doc-markdown-lossless` directly — can expose tree-frame exchange to
/// editor plugins without a new direct dependency.
pub mod lossless_tree {
    pub use agent_doc_markdown_lossless::{
        LosslessProjection, project, projection_from_bytes, projection_to_bytes, restore,
        whole_document_tree_builds_on_this_thread,
    };
}

use document_cell_merge::MergeConflictAdvisory;

/// Merge implementation to use for a pure three-way merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeEngine {
    /// Node-keyed semantic merge over the component overlay.
    Semantic,
    /// Per-cell merge over parsed document components.
    Cell,
}

/// Inputs for a pure agent-doc three-way merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeRequest<'a> {
    /// Common ancestor text.
    pub base: &'a str,
    /// Agent-authored candidate text.
    pub agent: &'a str,
    /// Operator-visible text from the realtime document.
    pub operator: &'a str,
    pub engine: MergeEngine,
}

impl<'a> MergeRequest<'a> {
    /// Build a semantic merge request.
    pub fn semantic(base: &'a str, agent: &'a str, operator: &'a str) -> Self {
        Self {
            base,
            agent,
            operator,
            engine: MergeEngine::Semantic,
        }
    }

    /// Build a per-cell merge request.
    pub fn cell(base: &'a str, agent: &'a str, operator: &'a str) -> Self {
        Self {
            base,
            agent,
            operator,
            engine: MergeEngine::Cell,
        }
    }
}

/// Result of a pure merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePlan {
    /// The document text produced by the selected merge engine.
    pub merged_doc: String,
    /// Cycle-local semantic merge conflict advisories.
    pub conflict_advisories: Vec<MergeConflictAdvisory>,
    /// Cell-level conflicts recorded by the per-cell engine.
    pub conflicts: Vec<CellConflict>,
    pub engine: MergeEngine,
    /// True when the per-cell engine declined and the caller must choose another
    /// pure merge strategy before scheduling any realtime write.
    pub fell_back: bool,
    /// The agent side the engine actually merged: the request's agent text with
    /// revision twins of operator additions projected out (`typingforkdup`).
    /// Any guard that bounds the merge by "what each side added" must read this,
    /// not the raw request -- an unprojected twin leaves a spare slot in such a
    /// bound (`formal/tla/AdmissionSplitMergeTwinOutputWedge.cfg`).
    pub merged_agent: String,
    /// Agent-side item occurrences removed as revision twins.
    pub revision_twins_collapsed: usize,
    /// `#componentownclose`: why the merge refused to rewrite component spans.
    /// Set when the operator side, the agent side, or the engine's result has a
    /// component parse failure (an unclosed opener or a close that names a
    /// different component). `fell_back` is then `true` and `merged_doc` is the
    /// operator text unchanged: no component may be ended at a sibling's close,
    /// and no sibling's markers or body may be absorbed or dropped.
    pub structure_refusal: Option<String>,
}

/// Merge three document revisions without side effects.
///
/// Every engine runs behind one projection of its agent input: an agent-side
/// list item that is an earlier revision (prefix or equal) of an item the
/// operator added since `base` is the same authored item, so it is removed
/// before the engine can emit it as a second item (`typingforkdup`,
/// [`revision_twin`]). Projecting the input -- not filtering each engine's
/// output -- is what keeps callers' additions-based guards sound; see
/// `formal/tla/AdmissionSplitMerge.tla`.
pub fn merge(request: MergeRequest<'_>) -> MergePlan {
    let projection =
        revision_twin::project_out_revision_twins(request.base, request.agent, request.operator);
    let agent = projection.agent_text.as_str();
    let (merged_doc, conflict_advisories, conflicts, fell_back) = match request.engine {
        MergeEngine::Semantic => {
            let outcome =
                document_cell_merge::document_cell_merge(request.base, agent, request.operator);
            (
                outcome.merged_doc,
                outcome.conflict_advisories,
                Vec::new(),
                false,
            )
        }
        MergeEngine::Cell => {
            let outcome = cell_merge_3way(request.base, agent, request.operator);
            (
                outcome.merged_text,
                Vec::new(),
                outcome.conflicts,
                outcome.fell_back,
            )
        }
    };
    // `#componentownclose`: a span-based engine pairs each opener with the
    // next close it meets. On a side whose markers do not pair, that span runs
    // into (or past) a sibling component, and rewriting it deletes or absorbs
    // the sibling. Refuse instead: the caller must pick a character-level
    // strategy or keep the operator text, which stays editor-authoritative.
    let structure_refusal = [
        ("operator", request.operator),
        ("agent", agent),
        ("merged", merged_doc.as_str()),
    ]
    .into_iter()
    .find_map(|(side, text)| {
        agent_doc_element::element::component_parse_failure(text)
            .map(|reason| format!("{side}: {reason}"))
    });
    let (merged_doc, fell_back) = match &structure_refusal {
        Some(_) => (request.operator.to_string(), true),
        None => (merged_doc, fell_back),
    };
    let repaired_doc =
        agent_doc_element_queue::repair_generated_id_before_list_marker(&merged_doc).into_owned();
    MergePlan {
        merged_doc: repaired_doc,
        conflict_advisories,
        conflicts,
        engine: request.engine,
        fell_back,
        revision_twins_collapsed: projection.collapsed,
        merged_agent: projection.agent_text,
        structure_refusal,
    }
}

/// Resolve append-only conflicts in `git merge-file --diff3` output.
///
/// When the `||||||| original` section is empty or whitespace-only, both sides
/// added at the same insertion point without modifying existing content. Resolve
/// those blocks by concatenating ours first, then theirs. True conflicts keep the
/// original conflict block.
pub fn resolve_append_conflicts(merged: &str) -> (String, bool) {
    let mut result = String::new();
    let mut has_remaining = false;
    let lines: Vec<&str> = merged.lines().collect();
    let len = lines.len();
    let mut i = 0;

    while i < len {
        if !lines[i].starts_with("<<<<<<< ") {
            result.push_str(lines[i]);
            result.push('\n');
            i += 1;
            continue;
        }

        let conflict_start = i;
        i += 1;

        let mut ours_lines: Vec<&str> = Vec::new();
        while i < len && !lines[i].starts_with("||||||| ") && !lines[i].starts_with("=======") {
            ours_lines.push(lines[i]);
            i += 1;
        }

        let mut original_lines: Vec<&str> = Vec::new();
        if i < len && lines[i].starts_with("||||||| ") {
            i += 1;
            while i < len && !lines[i].starts_with("=======") {
                original_lines.push(lines[i]);
                i += 1;
            }
        }

        if i < len && lines[i].starts_with("=======") {
            i += 1;
        }

        let mut theirs_lines: Vec<&str> = Vec::new();
        while i < len && !lines[i].starts_with(">>>>>>> ") {
            theirs_lines.push(lines[i]);
            i += 1;
        }

        if i < len && lines[i].starts_with(">>>>>>> ") {
            i += 1;
        }

        let is_append_only = original_lines.iter().all(|l| l.trim().is_empty());

        if is_append_only {
            for line in &ours_lines {
                result.push_str(line);
                result.push('\n');
            }
            for line in &theirs_lines {
                result.push_str(line);
                result.push('\n');
            }
        } else {
            has_remaining = true;
            result.push_str(lines[conflict_start]);
            result.push('\n');
            for line in &ours_lines {
                result.push_str(line);
                result.push('\n');
            }
            if !original_lines.is_empty() {
                result.push_str("||||||| original\n");
                for line in &original_lines {
                    result.push_str(line);
                    result.push('\n');
                }
            }
            result.push_str("=======\n");
            for line in &theirs_lines {
                result.push_str(line);
                result.push('\n');
            }
            result.push_str(">>>>>>> your-edits\n");
        }
    }

    if !merged.ends_with('\n') && result.ends_with('\n') {
        result.pop();
    }

    (result, has_remaining)
}

/// Document-model classification of a merge result (operator directives 2026-07-03:
/// "the document model should account for all 5 merge_3way cases"; "corrupted
/// document should have a special designation"; "bad markers / frontmatter could
/// be repairable"). The merge reports WHAT it produced structurally, so callers
/// react deliberately instead of silently committing a scrambled or corrupt doc.
///
/// The `Corrupted` variant carries a `repairable` hint derived from the corruption
/// class: duplicate-singleton / orphaned-marker corruption is usually fixable by a
/// structural-normalize pass, whereas a hard parse error is not. The actual repair
/// (`normalize_template_structure` for markers, frontmatter repair) lives at the
/// orchestration layer that owns those passes — this crate only classifies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeClassification {
    /// A structurally-sound merged document.
    Clean { text: String, state: Vec<u8> },
    /// The merged document has bad element markers or frontmatter. `reason` is the
    /// [`agent_doc_element::element::structural_corruption_reason`] tag; `repairable`
    /// hints whether a structural-normalize pass is likely to recover it (the
    /// caller performs the repair and re-classifies).
    Corrupted {
        text: String,
        state: Vec<u8>,
        reason: String,
        repairable: bool,
    },
}

/// Whether a [`structural_corruption_reason`](agent_doc_element::element::structural_corruption_reason)
/// tag names a corruption a structural-normalize pass is likely to repair
/// (duplicate singleton blocks, orphaned/unbalanced markers) vs. a hard parse
/// failure or malformed attribute that needs operator/agent intervention.
pub fn corruption_is_repairable(reason: &str) -> bool {
    reason.starts_with("duplicate_singleton_component")
        || reason.starts_with("orphan")
        || reason.starts_with("unbalanced")
}

/// Classify a CRDT merge (`merge_contents_crdt`) as [`MergeClassification::Clean`]
/// or [`MergeClassification::Corrupted`] via the shared element structural
/// validator — the document-model outcome callers consult before adopting merged
/// text. A corrupt result must never be committed as-is; the caller repairs
/// (when `repairable`) or fails closed.
pub fn merge_contents_crdt_classified(
    base_state: Option<&[u8]>,
    ours: &str,
    theirs: &str,
) -> anyhow::Result<MergeClassification> {
    let (text, state) = merge_contents_crdt(base_state, ours, theirs)?;
    match agent_doc_element::element::structural_corruption_reason(&text) {
        Some(reason) => {
            let repairable = corruption_is_repairable(&reason);
            Ok(MergeClassification::Corrupted {
                text,
                state,
                reason,
                repairable,
            })
        }
        None => Ok(MergeClassification::Clean { text, state }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_cell_merge::MergeConflictReason;

    #[test]
    fn classified_sound_merge_is_clean() {
        let base = "<!-- agent:exchange -->\nQ.\n<!-- /agent:exchange -->\n";
        let bs = crate::crdt::CrdtDoc::from_text(base).encode_state();
        let ours = "<!-- agent:exchange -->\nQ.\n\n### Re: Q\n\nA.\n<!-- /agent:exchange -->\n";
        let out = merge_contents_crdt_classified(Some(&bs), ours, base).unwrap();
        assert!(matches!(out, MergeClassification::Clean { .. }), "{out:?}");
    }

    /// Any-heading prefix: a CRDT merge of a document whose run opener shares
    /// a non-matching heading (`## Queue: Main`) is Clean, keeps the opener on
    /// its heading line, and lands both sides' queue edits.
    #[test]
    fn classified_merge_keeps_a_heading_prefixed_opener_clean() {
        let opener = "## Queue: Main <!-- agent:run id=\"main\" subagents preset=\"#spec-test-build-install-commit-push\" priority go -->\n";
        let doc = |exchange: &str, items: &str| {
            format!(
                "<!-- agent:exchange -->\nQ.\n{exchange}<!-- /agent:exchange -->\n\n{opener}{items}<!-- /agent:run -->\n"
            )
        };
        let base = doc("", "- first\n");
        let bs = crate::crdt::CrdtDoc::from_text(&base).encode_state();
        let ours = doc("\n### Re: Q\n\nA.\n", "- first\n");
        let theirs = doc("", "- first\n- operator second\n");
        match merge_contents_crdt_classified(Some(&bs), &ours, &theirs).unwrap() {
            MergeClassification::Clean { text, .. } => {
                assert_eq!(
                    text,
                    doc("\n### Re: Q\n\nA.\n", "- first\n- operator second\n")
                );
            }
            other => panic!("heading-prefixed opener must merge clean: {other:?}"),
        }
    }

    /// `#blanksubitem`: an operator's blank subitem stays where it is through
    /// a queue merge. An agent-only copy (the operator never had it, or
    /// deleted it) is not written back, so it cannot drift under a
    /// neighboring row.
    #[test]
    fn queue_merge_keeps_operator_blank_subitem_and_drops_agent_only_copy() {
        let doc = |items: &str| {
            format!(
                "<!-- agent:exchange -->\nQ.\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n{items}<!-- /agent:queue -->\n"
            )
        };
        let items = concat!(
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/293\n",
            "  - %% fix(promotion): skip a source target that has no sdk-dev %%\n",
            "  - real child\n",
        );
        let blank = concat!(
            "- ### https://github.com/haiven-dev/haiven-sdk/pull/293\n",
            "  - %% fix(promotion): skip a source target that has no sdk-dev %%\n",
            "      - \n",
            "  - real child\n",
        );
        let base = doc(items);
        let state = crate::crdt::CrdtDoc::from_text(&base).encode_state();
        let merged = merge_contents_crdt(Some(&state), &base, &doc(blank))
            .unwrap()
            .0;
        assert!(
            merged.contains(blank),
            "merge must keep the operator's blank subitem in place:\n{merged}"
        );

        let merged = merge_contents_crdt(Some(&state), &doc(blank), &base)
            .unwrap()
            .0;
        assert!(
            merged.contains(items),
            "merge must not write an agent-only blank subitem:\n{merged}"
        );
    }

    #[test]
    fn classified_designates_repairable_marker_corruption() {
        // A document that already carries a DUPLICATE singleton exchange block
        // (ours == theirs so the merge is identity) is designated Corrupted, and the
        // marker corruption class is flagged repairable (a normalize pass recovers).
        let corrupt = "<!-- agent:exchange -->\nA\n<!-- /agent:exchange -->\n\
<!-- agent:exchange -->\nB\n<!-- /agent:exchange -->\n";
        match merge_contents_crdt_classified(None, corrupt, corrupt).unwrap() {
            MergeClassification::Corrupted {
                reason, repairable, ..
            } => {
                assert!(
                    repairable,
                    "marker corruption should be repairable: {reason}"
                );
            }
            other => panic!("expected Corrupted, got {other:?}"),
        }
    }

    const BASE: &str = r#"<!-- agent:queue -->
- [ ] [#task] old text
<!-- /agent:queue -->
"#;

    #[test]
    fn document_cell_merge_keeps_operator_edit_on_same_queue_node() {
        let agent = r#"<!-- agent:queue -->
- [ ] [#task] agent text
<!-- /agent:queue -->
"#;
        let operator = r#"<!-- agent:queue -->
- [ ] [#task] operator typed text
<!-- /agent:queue -->
"#;

        let plan = merge(MergeRequest::semantic(BASE, agent, operator));

        assert_eq!(plan.engine, MergeEngine::Semantic);
        assert!(plan.merged_doc.contains("operator typed text"));
        assert!(!plan.merged_doc.contains("agent text"));
        assert_eq!(plan.conflict_advisories.len(), 1);
        assert_eq!(
            plan.conflict_advisories[0].reason,
            MergeConflictReason::SameNodeOperatorOverride
        );
    }

    #[test]
    fn recap_is_agent_owned_so_a_closeout_keeps_its_replacement() {
        assert_eq!(component_conflict_policy("recap"), ConflictPolicy::OursWins);
    }

    #[test]
    fn custom_components_default_to_operator_authority() {
        assert_eq!(
            component_conflict_policy("signals"),
            ConflictPolicy::TheirsWins
        );
        assert_eq!(
            component_conflict_policy("custom-plugin"),
            ConflictPolicy::TheirsWins
        );
    }

    #[test]
    fn resolve_append_only_conflict() {
        let merged = concat!(
            "Before conflict\n",
            "<<<<<<< agent-response\n",
            "Agent added this line.\n",
            "||||||| original\n",
            "=======\n",
            "User added this line.\n",
            ">>>>>>> your-edits\n",
            "After conflict\n"
        );
        let (resolved, has_remaining) = resolve_append_conflicts(merged);
        assert!(!has_remaining);
        assert!(resolved.contains("Agent added this line."));
        assert!(resolved.contains("User added this line."));
        assert!(!resolved.contains("<<<<<<<"));
        assert!(!resolved.contains(">>>>>>>"));
        let agent_pos = resolved.find("Agent added this line.").unwrap();
        let user_pos = resolved.find("User added this line.").unwrap();
        assert!(agent_pos < user_pos);
    }

    #[test]
    fn preserve_true_conflict() {
        let merged = concat!(
            "<<<<<<< agent-response\n",
            "Agent changed this.\n",
            "||||||| original\n",
            "Original line that both sides modified.\n",
            "=======\n",
            "User changed this differently.\n",
            ">>>>>>> your-edits\n"
        );
        let (resolved, has_remaining) = resolve_append_conflicts(merged);
        assert!(has_remaining);
        assert!(resolved.contains("<<<<<<<"));
        assert!(resolved.contains(">>>>>>>"));
        assert!(resolved.contains("Original line that both sides modified."));
    }

    #[test]
    fn mixed_append_and_true_conflicts() {
        let merged = concat!(
            "Clean line.\n",
            "<<<<<<< agent-response\n",
            "Agent appended here.\n",
            "||||||| original\n",
            "=======\n",
            "User appended here.\n",
            ">>>>>>> your-edits\n",
            "Middle line.\n",
            "<<<<<<< agent-response\n",
            "Agent rewrote this.\n",
            "||||||| original\n",
            "Was originally this.\n",
            "=======\n",
            "User rewrote this differently.\n",
            ">>>>>>> your-edits\n",
            "End line.\n"
        );
        let (resolved, has_remaining) = resolve_append_conflicts(merged);
        assert!(has_remaining);
        assert!(resolved.contains("Agent appended here."));
        assert!(resolved.contains("User appended here."));
        assert!(resolved.contains("<<<<<<<"));
        assert!(resolved.contains("Was originally this."));
    }

    #[test]
    fn no_conflicts_passthrough() {
        let merged = "Line one.\nLine two.\nLine three.\n";
        let (resolved, has_remaining) = resolve_append_conflicts(merged);
        assert!(!has_remaining);
        assert_eq!(resolved, merged);
    }

    #[test]
    fn multiline_append_conflict() {
        let merged = concat!(
            "<<<<<<< agent-response\n",
            "Agent line 1.\n",
            "Agent line 2.\n",
            "Agent line 3.\n",
            "||||||| original\n",
            "=======\n",
            "User line 1.\n",
            "User line 2.\n",
            ">>>>>>> your-edits\n"
        );
        let (resolved, has_remaining) = resolve_append_conflicts(merged);
        assert!(!has_remaining);
        assert!(resolved.contains("Agent line 1.\nAgent line 2.\nAgent line 3.\n"));
        assert!(resolved.contains("User line 1.\nUser line 2.\n"));
        assert!(resolved.find("Agent line 1.").unwrap() < resolved.find("User line 1.").unwrap());
    }

    #[test]
    fn cell_merge_is_exposed_as_a_pure_plan() {
        let _guard = crate::document_cell::CELL_MERGE_ENV_LOCK.lock();
        let prior_conflict_markers =
            std::env::var(crate::document_cell::CELL_MERGE_CONFLICT_MARKERS_ENV).ok();
        struct RestoreConflictMarkers(Option<String>);
        impl Drop for RestoreConflictMarkers {
            fn drop(&mut self) {
                unsafe {
                    match self.0.take() {
                        Some(value) => std::env::set_var(
                            crate::document_cell::CELL_MERGE_CONFLICT_MARKERS_ENV,
                            value,
                        ),
                        None => std::env::remove_var(
                            crate::document_cell::CELL_MERGE_CONFLICT_MARKERS_ENV,
                        ),
                    }
                }
            }
        }
        let _restore_conflict_markers = RestoreConflictMarkers(prior_conflict_markers);
        unsafe {
            std::env::set_var(crate::document_cell::CELL_MERGE_CONFLICT_MARKERS_ENV, "0");
        }

        let agent = r#"<!-- agent:queue -->
- [ ] [#task] agent text
<!-- /agent:queue -->
"#;
        let operator = r#"<!-- agent:queue -->
- [ ] [#task] operator typed text
<!-- /agent:queue -->
"#;

        let plan = merge(MergeRequest::cell(BASE, agent, operator));

        assert_eq!(plan.engine, MergeEngine::Cell);
        assert!(!plan.fell_back);
        assert!(plan.merged_doc.contains("operator typed text"));
        assert!(!plan.merged_doc.contains("agent text"));
    }

    #[test]
    fn crate_manifest_excludes_realtime_and_turn_dependencies() {
        let manifest = include_str!("../Cargo.toml");
        for forbidden in [
            "agent-doc-core",
            "agent-doc-orchestration",
            "git2",
            "interprocess",
            "notify",
            "rusqlite",
            "tmux-router",
        ] {
            assert!(
                !manifest.contains(forbidden),
                "agent-doc-merge must stay pure; found forbidden dependency {forbidden}"
            );
        }
    }

    /// `#componentownclose`: the incident shape (loop followed by todo) merged
    /// with an agent-side loop repaint while the operator deletes loop rows,
    /// then the loop close, then through the todo body. With every component
    /// closed by its own tag the todo survives byte-for-byte; with a missing or
    /// mismatched close both engines refuse and hand back the operator text.
    #[test]
    fn componentownclose_merge_never_absorbs_or_drops_the_sibling_todo() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit};
        for style in fx::ALL_STYLES {
            let base = fx::document(style, LoopEdit::None);
            let agent = base.replacen("- 🔄 release + publish\n", "- 📥 release + publish\n", 1);
            assert_ne!(agent, base);
            let todo = fx::todo_region(style);
            for edit in fx::ALL_EDITS {
                let operator = fx::document(style, edit);
                for request in [
                    MergeRequest::semantic(&base, &agent, &operator),
                    MergeRequest::cell(&base, &agent, &operator),
                ] {
                    let engine = request.engine;
                    let plan = merge(request);
                    let label = format!("{style:?}/{edit:?}/{engine:?}");
                    if fx::edit_is_structurally_valid(edit) {
                        assert!(plan.structure_refusal.is_none(), "{label}");
                        if !plan.fell_back {
                            assert_eq!(
                                plan.merged_doc.matches(&todo).count(),
                                1,
                                "{label}:\n{}",
                                plan.merged_doc
                            );
                            assert!(plan.merged_doc.ends_with(fx::tail_region()), "{label}");
                            assert!(
                                agent_doc_element::element::parse(&plan.merged_doc).is_ok(),
                                "{label}"
                            );
                        }
                    } else {
                        let refusal = plan
                            .structure_refusal
                            .as_deref()
                            .unwrap_or_else(|| panic!("{label}: must refuse"));
                        assert!(refusal.starts_with("operator: "), "{label}: {refusal}");
                        assert!(plan.fell_back, "{label}");
                        assert_eq!(plan.merged_doc, operator, "{label}");
                        if fx::edit_keeps_todo(edit) {
                            assert_eq!(plan.merged_doc.matches(&todo).count(), 1, "{label}");
                        }
                    }
                }
            }
        }
    }

    /// Precondition for the gate above: without it, the raw span engine pairs
    /// the incident's loop opener with end-of-document. It buffers Backlog and
    /// Review as the loop's body and re-emits a todo after them, producing
    /// a structurally invalid document. If this stops reproducing, the gate
    /// test proves nothing.
    #[test]
    fn componentownclose_raw_span_engine_runs_past_a_foreign_close() {
        use agent_doc_element::sibling_span_fixture::{self as fx, LoopEdit};
        for style in fx::ALL_STYLES {
            let base = fx::document(style, LoopEdit::None);
            let agent = base.replacen("- 🔄 release + publish\n", "- 📥 release + publish\n", 1);
            let operator = fx::document(style, LoopEdit::DeleteThroughTodoBody);
            let raw = crate::document_cell_merge::document_cell_merge(&base, &agent, &operator)
                .merged_doc;
            assert_ne!(raw, operator, "{style:?}");
            assert!(
                agent_doc_element::element::parse(&raw).is_err(),
                "{style:?}:\n{raw}"
            );
        }
    }
}
