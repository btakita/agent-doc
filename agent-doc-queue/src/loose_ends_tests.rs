use super::*;

/// The anonymized live session the digest was designed from: operator
/// decisions and actions, agent follow-ups, blocked rows, a prompt blocker,
/// a Waiting-on-you item, struck rows, and three running workers.
const SESSION: &str = include_str!("../tests/fixtures/loose_ends_session.md");

/// `#looseends`: the three operator cleanup rows asking to tidy agent-doc's
/// own artifacts (`q-8eeadf7937c8`, `q-dade5157fe53`, `q-e107b04c1cd5`) are
/// self-repaired, so they hold no work for the tree's 🗑️/🔒 indicator and
/// are not loose ends either: the digest, the top-level counts and the keep
/// indicator read one classifier.
const SESSION_DIGEST: &str = concat!(
    "- **Decide** (4)\n",
    "  - Decide whether to retain separate 262 and 263 modular ZIPs or authorize the combined `262` through… `[#q-0e29d5fdf1c4]`\n",
    "  - decide whether to refresh the VS Code package `[#q-cb3ac1276fd3]`\n",
    "  - decide whether to revoke the PyPI API token named **`publish 2026-11-13`** `[#q-5d1c0f2e9a77]`\n",
    "  - Decide whether backlog #ghrecvpolicy stays open in the backlog or moves to the icebox `[#ghrecvpolicypark]`\n",
    "- **Do** (1)\n",
    "  - unlock the `login` keyring once by running `gnome-keyring-unlock-login` in a terminal `[#q-a1b2c3d4e5f6]`\n",
    "- **Blocked** (3)\n",
    "  - blocked by `[#prompt-blocker-b0ddfbae2f94]`: Use chromium-bridge to perform the steps `[#jbfrontendswap]`\n",
    "  - blocked: GH #40 recipient-side auto_create_components policy; blocked until multi-user workspace access… `[#ghrecvpolicy]`\n",
    "  - blocked: Use chromium-bridge to perform the steps `[#prompt-blocker-b0ddfbae2f94]`\n",
    "- **Running** (3)\n",
    "  - The recap says `- 4 decisions for you`, `- 4 cleanup rows`, `- 3 blocked` `[#subagent:recapids#1]`\n",
    "  - check the agent-doc CI run for `53fa578ad6` on `main` `[#subagent:ci53#1]`\n",
    "  - In a subagent: fix agent-doc issues in sample-dev.md: Stop hook timed out after 5.0s waiting for… `[#subagent:sampledevhook#1]`\n",
);

fn digest_body(document: &str) -> String {
    let components = element::parse(document).unwrap();
    let component = components
        .iter()
        .find(|component| component.name == LOOSE_ENDS_COMPONENT)
        .expect("agent:loose-ends present");
    component.content(document).to_string()
}

#[test]
fn session_digest_groups_every_open_row_by_id() {
    let synced = reconcile_loose_ends(SESSION).unwrap().expect("inserted");
    assert_eq!(digest_body(&synced), SESSION_DIGEST);
    // Inserted near the top: directly above `agent:active`.
    assert!(
        synced.contains(&format!(
            "<!-- /agent:status -->\n\n## Loose ends <!-- agent:loose-ends -->\n{SESSION_DIGEST}<!-- /agent:loose-ends -->\n\n## Active <!-- agent:active priority -->\n"
        )),
        "{synced}"
    );
}

#[test]
fn agent_work_and_closed_rows_never_reach_decide_or_do() {
    let ends = loose_ends(SESSION).unwrap();
    let operator = ends
        .iter()
        .filter(|end| matches!(end.group, LooseEndGroup::Decide | LooseEndGroup::Do))
        .collect::<Vec<_>>();
    // A `🙋` row whose own owner label is `agent:` is agent work.
    assert!(
        !ends.iter().any(|end| end.id == "q-0f9e8d7c6b5a"),
        "{ends:#?}"
    );
    // The agent action item inside a response tree, the plain operator
    // prompt, and struck rows are not loose ends.
    for end in &operator {
        assert!(!end.text.contains("find and fix the exact step"), "{end:?}");
        assert!(!end.text.contains("duplicated my prompt"), "{end:?}");
        assert!(!end.text.contains("stray runbooks controller"), "{end:?}");
    }
    // Running rows are named by their attempt owner label.
    let running = ends
        .iter()
        .filter(|end| end.group == LooseEndGroup::Running)
        .map(|end| end.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        running,
        [
            "subagent:recapids#1",
            "subagent:ci53#1",
            "subagent:sampledevhook#1"
        ]
    );
}

#[test]
fn a_second_sync_is_a_no_op() {
    let synced = reconcile_loose_ends(SESSION).unwrap().unwrap();
    assert_eq!(reconcile_loose_ends(&synced).unwrap(), None);
}

#[test]
fn a_stale_digest_is_re_rendered_and_nothing_open_when_all_resolved() {
    let synced = reconcile_loose_ends(SESSION).unwrap().unwrap();
    // Strike the one keyring action: it leaves Do on the next sync.
    let struck = synced.replace(
        "- ### 🙋 follow up on an action item from queue item “[from:chat key=keyring] fix the gh keyring hang”: operator: unlock",
        "- ### ~~follow up on an action item from queue item “[from:chat key=keyring] fix the gh keyring hang”: operator: unlock",
    );
    let struck = struck.replace(
        "in a terminal. [operator-verify] [#q-a1b2c3d4e5f6]\n",
        "in a terminal. [operator-verify] [#q-a1b2c3d4e5f6]~~\n",
    );
    let resynced = reconcile_loose_ends(&struck).unwrap().unwrap();
    let body = digest_body(&resynced);
    assert!(!body.contains("- **Do**"), "{body}");
    assert!(!body.contains("q-a1b2c3d4e5f6"), "{body}");

    let empty = concat!(
        "## Loose ends <!-- agent:loose-ends -->\n",
        "- **Do** (1)\n",
        "  - `[#q-a1b2c3d4e5f6]` unlock the keyring\n",
        "<!-- /agent:loose-ends -->\n\n",
        "## Active <!-- agent:active -->\n<!-- /agent:active -->\n\n",
        "## Run <!-- agent:run id=\"main\" -->\n",
        "- ~~unlock the keyring [operator-verify] [#q-a1b2c3d4e5f6]~~\n",
        "<!-- /agent:run -->\n",
    );
    let resolved = reconcile_loose_ends(empty).unwrap().unwrap();
    assert_eq!(digest_body(&resolved), "Nothing open\n");
    assert_eq!(reconcile_loose_ends(&resolved).unwrap(), None);
}

#[test]
fn missing_digest_is_inserted_only_in_a_managed_session_with_open_rows() {
    let no_active = concat!(
        "## Run <!-- agent:run id=\"main\" -->\n",
        "- ⛔ ⟦blocked by gate⟧ do [#work]\n",
        "<!-- /agent:run -->\n",
    );
    assert_eq!(reconcile_loose_ends(no_active).unwrap(), None);
    let nothing_open = concat!(
        "## Active <!-- agent:active -->\n<!-- /agent:active -->\n\n",
        "## Run <!-- agent:run id=\"main\" -->\n",
        "- ~~done~~\n",
        "- plain queued work\n",
        "<!-- /agent:run -->\n",
    );
    assert_eq!(reconcile_loose_ends(nothing_open).unwrap(), None);
}

#[test]
fn operator_lines_typed_under_the_digest_are_kept() {
    let synced = reconcile_loose_ends(SESSION).unwrap().unwrap();
    let noted = synced.replace(
        "  - decide whether to refresh the VS Code package `[#q-cb3ac1276fd3]`\n",
        "  - decide whether to refresh the VS Code package `[#q-cb3ac1276fd3]`\n    - later, after the release\n",
    );
    let noted = noted.replace(
        "<!-- /agent:loose-ends -->",
        "my own note\n<!-- /agent:loose-ends -->",
    );
    assert_eq!(
        reconcile_loose_ends(&noted).unwrap(),
        None,
        "already current"
    );
    // Re-rendering after a queue change keeps both lines.
    let changed = noted.replace(
        "[operator-verify] [#q-a1b2c3d4e5f6]",
        "[operator-verify] [#q-a1b2c3d4e5f6] now",
    );
    let resynced = reconcile_loose_ends(&changed).unwrap().unwrap_or(changed);
    let body = digest_body(&resynced);
    assert!(
        body.contains(
            "refresh the VS Code package `[#q-cb3ac1276fd3]`\n    - later, after the release\n"
        ),
        "{body}"
    );
    assert!(body.ends_with("my own note\n"), "{body}");
}

/// `#loosesplicefragment`: sdk-dev kept `  - t:sbx10`'s leftover…` and a blank
/// bullet after every loose-ends render. The fragment is the tail of
/// `subagent:sbx10`, not a line the operator typed.
#[test]
fn a_mid_token_digest_splice_is_not_kept_as_operator_text() {
    let document = concat!(
        "## Loose ends <!-- agent:loose-ends -->\n",
        "<!-- /agent:loose-ends -->\n\n",
        "## Active <!-- agent:active -->\n<!-- /agent:active -->\n\n",
        "## Run <!-- agent:run id=\"main\" -->\n",
        "- ### 🙋 [#q-989ba8e3d773] follow-up: operator: decide whether to delete `subagent:sbx10`'s leftover inactive row `sbx-chat-full-safety-test-20261124` (id 22) the same way. I left it alone because it was outside this item. [operator-verify] [#q-b6a3bd9674f9]\n",
        "<!-- /agent:run -->\n",
    );
    let synced = reconcile_loose_ends(document).unwrap().unwrap();
    let body = digest_body(&synced);
    assert!(
        body.contains("subagent:sbx10"),
        "the live decide row stays: {body}"
    );
    let corrupted = synced.replace(
        "<!-- /agent:loose-ends -->",
        "  - \n  - t:sbx10`'s leftover inactive row…\n<!-- /agent:loose-ends -->",
    );
    let resynced = reconcile_loose_ends(&corrupted)
        .unwrap()
        .unwrap_or(corrupted);
    let body = digest_body(&resynced);
    assert!(
        !body.lines().any(|line| line.contains("  - t:sbx10")),
        "the splice fragment must not stick: {body}"
    );
    assert!(
        !body.lines().any(|line| line.trim() == "-"),
        "an empty digest bullet must not stick: {body}"
    );
    assert!(body.contains("[#q-b6a3bd9674f9]"), "{body}");
    assert_eq!(
        reconcile_loose_ends(&resynced).unwrap(),
        None,
        "byte-stable"
    );
}

/// `#followupshorttitle`: a short-form follow-up row lists by its own
/// `[#q-…]` with its action as the imperative. The `[#origin]` it follows up
/// never names it, and neither does the origin's text.
#[test]
fn a_short_form_followup_lists_by_its_own_id_and_action() {
    let document = concat!(
        "## Loose ends <!-- agent:loose-ends -->\n",
        "<!-- /agent:loose-ends -->\n\n",
        "## Active <!-- agent:active -->\n<!-- /agent:active -->\n\n",
        "## Run <!-- agent:run id=\"main\" -->\n",
        "- ### ~~do [#checkadragainst]~~\n",
        "- ### 🙋 [#checkadragainst] follow-up: operator: decide whether to keep the ADR check [operator-verify] [#q-0123456789ab]\n",
        "- ### 🙋 [#checkadragainst] follow-up: operator: approve PR 9 [operator-verify]\n",
        "<!-- /agent:run -->\n",
    );
    let synced = reconcile_loose_ends(document).unwrap().unwrap();
    let body = digest_body(&synced);
    assert!(
        body.contains("  - decide whether to keep the ADR check `[#q-0123456789ab]`\n"),
        "{body}"
    );
    assert!(!body.contains("`[#checkadragainst]`"), "{body}");
    assert!(!body.contains("follow-up:"), "{body}");

    let tree = crate::queue_tree::queue_tree(&synced, &Default::default()).unwrap();
    for node in tree
        .nodes
        .iter()
        .filter(|node| node.full_text.contains("follow-up:"))
    {
        assert_ne!(node.id.as_deref(), Some("checkadragainst"), "{node:?}");
        let label = crate::queue_tree::RowRef::of(node).label();
        assert!(!label.contains("checkadragainst"), "{label}");
        assert!(label.starts_with("`operator: "), "{label}");
    }
}

/// A session with `n` operator decisions, as `🙋` follow-up rows.
fn many_decisions(n: usize, marker: &str) -> String {
    let mut document = format!(
        "## Loose ends {marker}\n<!-- /agent:loose-ends -->\n\n## Active <!-- agent:active -->\n<!-- /agent:active -->\n\n## Run <!-- agent:run id=\"main\" -->\n"
    );
    for index in 0..n {
        document.push_str(&format!(
            "- ### 🙋 [#q-00000000f000] follow-up: operator: decide whether to keep option {index} [operator-verify] [#q-{index:012x}]\n"
        ));
    }
    document.push_str("<!-- /agent:run -->\n");
    document
}

/// `#looseendscap`: a group shows at most seven entries, then one `+N more`
/// line naming the `queue tree` lens that lists the whole group; the heading
/// keeps the full count, and a second sync is a no-op.
#[test]
fn each_group_is_capped_with_a_more_line_and_keeps_its_count() {
    let document = many_decisions(10, "<!-- agent:loose-ends -->");
    let synced = reconcile_loose_ends(&document).unwrap().unwrap();
    let body = digest_body(&synced);
    assert!(body.starts_with("- **Decide** (10)\n"), "{body}");
    let entries = body
        .lines()
        .filter(|line| line.starts_with("  - decide whether"))
        .count();
    assert_eq!(entries, DEFAULT_GROUP_LIMIT, "{body}");
    assert!(
        body.ends_with("  - +3 more: `agent-doc queue tree <FILE> --state decide`\n"),
        "{body}"
    );
    assert_eq!(reconcile_loose_ends(&synced).unwrap(), None, "byte-stable");

    // The component's `limit` attribute overrides the cap; `limit=all` lifts it.
    let two = many_decisions(10, "<!-- agent:loose-ends limit=2 -->");
    let body = digest_body(&reconcile_loose_ends(&two).unwrap().unwrap());
    assert!(body.contains("  - +8 more: "), "{body}");
    let all = many_decisions(10, "<!-- agent:loose-ends limit=all -->");
    let body = digest_body(&reconcile_loose_ends(&all).unwrap().unwrap());
    assert!(!body.contains(" more: "), "{body}");
    assert_eq!(body.lines().count(), 11, "{body}");
}

/// `#looseendscap`: an entry the operator typed under stays shown past the
/// cap, with the typed line still beneath it.
#[test]
fn an_entry_with_operator_lines_is_never_hidden_by_the_cap() {
    let document = many_decisions(10, "<!-- agent:loose-ends limit=2 -->");
    let synced = reconcile_loose_ends(&document).unwrap().unwrap();
    // Typed under the ninth entry, which the cap hides: it is kept at the end.
    let noted = synced.replace(
        "<!-- /agent:loose-ends -->",
        "  - decide whether to keep option 8 `[#q-000000000008]`\n    - keep it\n<!-- /agent:loose-ends -->",
    );
    let resynced = reconcile_loose_ends(&noted).unwrap().unwrap_or(noted);
    let body = digest_body(&resynced);
    assert!(
        body.contains("  - decide whether to keep option 8 `[#q-000000000008]`\n    - keep it\n"),
        "{body}"
    );
    assert!(body.contains("  - +7 more: "), "{body}");
    assert_eq!(body.matches("[#q-000000000008]").count(), 1, "{body}");
    assert_eq!(
        reconcile_loose_ends(&resynced).unwrap(),
        None,
        "byte-stable"
    );
}

/// `#looseendscap`: a digest an earlier binary rendered id-first is
/// re-rendered id-last, and a line the operator typed under an old entry
/// stays under that entry.
#[test]
fn an_id_first_digest_migrates_and_keeps_operator_lines() {
    let document = many_decisions(1, "<!-- agent:loose-ends -->").replace(
        "<!-- /agent:loose-ends -->",
        "- **Decide** (1)\n  - `[#q-000000000000]` decide whether to keep option 0\n    - leaning yes\n<!-- /agent:loose-ends -->",
    );
    let synced = reconcile_loose_ends(&document).unwrap().unwrap();
    assert_eq!(
        digest_body(&synced),
        "- **Decide** (1)\n  - decide whether to keep option 0 `[#q-000000000000]`\n    - leaning yes\n"
    );
}

#[test]
fn the_limit_attribute_is_not_reported_as_misplaced() {
    let document = many_decisions(1, "<!-- agent:loose-ends limit=3 -->");
    let warning = crate::component_attrs::component_attr_warning(&document);
    assert!(
        warning
            .as_ref()
            .is_none_or(|warning| !warning.message_body().contains("limit")),
        "{warning:?}"
    );
}

#[test]
fn a_limit_that_is_not_a_number_is_reported_and_keeps_the_default() {
    let document = many_decisions(9, "<!-- agent:loose-ends limit=lots -->");
    let warning = crate::component_attrs::component_attr_warning(&document).expect("warns");
    assert!(
        warning.message_body().contains("`limit=lots`"),
        "{warning:?}"
    );
    let body = digest_body(&reconcile_loose_ends(&document).unwrap().unwrap());
    assert!(body.contains("  - +2 more: "), "{body}");
}

/// A queue with a subject head (`#subjectgroup`): an ask nested under it, an
/// ask under a pull-request head inside it, a column-0 ask whose
/// `subject=#billing` token names it, a column-0 ask with no subject, and one
/// whose token names no live head.
const SUBJECT_SESSION: &str = concat!(
    "## Loose ends <!-- agent:loose-ends -->\n<!-- /agent:loose-ends -->\n\n",
    "## Active <!-- agent:active -->\n<!-- /agent:active -->\n\n",
    "## Run <!-- agent:run id=\"main\" -->\n",
    "- ### Billing export [#billing]\n",
    "  - 🙋 [#q-00000000f000] follow-up: operator: approve the invoice export [operator-verify] [#q-000000000001]\n",
    "  - https://github.com/o/r/pull/7\n",
    "    %% invoice export PR %%\n",
    "    - 🙋 [#q-00000000f000] follow-up: operator: merge the export PR [operator-verify] [#q-000000000005]\n",
    "- 🙋 [#q-00000000f000] follow-up: operator: decide whether to drop CSV subject=#billing [operator-verify] [#q-000000000002]\n",
    "- 🙋 [#q-00000000f000] follow-up: operator: restart the IDE [operator-verify] [#q-000000000003]\n",
    "- 🙋 [#q-00000000f000] follow-up: operator: rotate the key subject=#nosuch [operator-verify] [#q-000000000004]\n",
    "<!-- /agent:run -->\n",
);

/// `#subjectgroup`: a row with a subject reads
/// `<imperative> — <subject title> `[#id]``, whether a subject head's tree
/// holds it (at any depth) or its own `subject=#<slug>` token names a live
/// head; the token itself is dropped from the imperative. A row with no
/// subject, or a token naming no live head, keeps its line unchanged, and a
/// second sync is a no-op.
#[test]
fn a_loose_end_names_the_subject_its_row_belongs_to() {
    let synced = reconcile_loose_ends(SUBJECT_SESSION)
        .unwrap()
        .expect("rendered");
    assert_eq!(
        digest_body(&synced),
        concat!(
            "- **Decide** (1)\n",
            "  - decide whether to drop CSV — Billing export `[#q-000000000002]`\n",
            "- **Do** (4)\n",
            "  - approve the invoice export — Billing export `[#q-000000000001]`\n",
            "  - merge the export PR — Billing export `[#q-000000000005]`\n",
            "  - restart the IDE `[#q-000000000003]`\n",
            "  - rotate the key subject=#nosuch `[#q-000000000004]`\n",
        )
    );
    assert_eq!(reconcile_loose_ends(&synced).unwrap(), None, "byte-stable");
}

/// `#subjectgroup`: the subject head is a heading, never a loose end, and
/// a struck head names no subject.
#[test]
fn a_struck_subject_head_names_no_subject() {
    let struck = SUBJECT_SESSION.replace(
        "- ### Billing export [#billing]\n",
        "- ### ~~Billing export [#billing]~~\n",
    );
    let ends = loose_ends(&struck).unwrap();
    assert!(!ends.iter().any(|end| end.id == "billing"), "{ends:#?}");
    let token_row = ends
        .iter()
        .find(|end| end.id == "q-000000000002")
        .expect("token row listed");
    assert!(!token_row.text.contains("Billing export"), "{token_row:?}");
}

/// `#subjectgroup`: a long subject title is cut at a word boundary, and a
/// typed line under a subject entry stays under it.
#[test]
fn a_long_subject_title_is_bounded_and_typed_lines_stay() {
    let long = SUBJECT_SESSION.replace(
        "Billing export [#billing]",
        "Billing export for the quarterly enterprise invoices and the reseller statements [#billing]",
    );
    let synced = reconcile_loose_ends(&long).unwrap().expect("rendered");
    let body = digest_body(&synced);
    let line = body
        .lines()
        .find(|line| line.ends_with("`[#q-000000000001]`"))
        .expect("entry");
    let title = line
        .split(" — ")
        .nth(1)
        .and_then(|rest| rest.strip_suffix(" `[#q-000000000001]`"))
        .expect("subject suffix");
    assert!(title.ends_with('…'), "{line}");
    assert!(title.chars().count() <= 61, "{line}");
    let noted = synced.replace(
        &format!("{line}\n"),
        &format!("{line}\n    - waiting on finance\n"),
    );
    let resynced = reconcile_loose_ends(&noted).unwrap();
    assert_eq!(resynced, None, "typed line kept in place: {noted}");
}

/// `#subjectgroup` created head: a row's titled token
/// (`subject=#<slug>:"<title>"`) is dropped whole from its entry, and a row
/// under a head whose slug the operator renamed names that head.
#[test]
fn a_created_heads_titled_token_is_dropped_from_the_entry() {
    let session = concat!(
        "## Loose ends <!-- agent:loose-ends -->\n<!-- /agent:loose-ends -->\n\n",
        "## Run <!-- agent:run id=\"main\" -->\n",
        "- ### Q1 invoices [#invoices]\n",
        "  - 🙋 [#q-00000000f000] follow-up: operator: approve the export subject=#billing:\"Invoice export\" [operator-verify] [#q-000000000001]\n",
        "<!-- /agent:run -->\n",
    );
    let ends = loose_ends(session).unwrap();
    let end = ends
        .iter()
        .find(|end| end.id == "q-000000000001")
        .expect("row listed");
    assert_eq!(end.text, "approve the export — Q1 invoices", "{end:?}");
}
