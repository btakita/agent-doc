//! `#subjectgroup` created heads (option B, operator 2026-12-21,
//! [#q-e21c3d67a339]): a follow-up whose `subject=#<slug>` names no live head
//! creates `- ### <title> [#<slug>]` with the row under it. The head is the
//! operator's row once written: placement matches its slug, never its title,
//! and nothing rewrites it.

use super::*;

const PR12: &str = "https://github.com/example/app/pull/12";

fn unclaimed(_: &str) -> bool {
    false
}

fn group(document: &str) -> String {
    group_followups_under_heads(document, &unclaimed).0
}

fn queue(rows: &str) -> String {
    format!("## Run <!-- agent:run id=main -->\n{rows}<!-- /agent:run -->\n")
}

const ORIGIN: &str = "do the thing [#q-bbbb00000001]";

fn origin_queue() -> String {
    queue(concat!(
        "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
        "- later work\n",
    ))
}

fn followup(text: &str) -> String {
    format!("[#q-bbbb00000001] follow-up: {text} [operator-verify]")
}

fn plan(document: &str, origin: &str, items: &[String]) -> String {
    crate::queue_inbound::plan_queue_followups(document, "main", origin, items).unwrap()
}

fn body(document: &str) -> &str {
    let start = document.find("-->\n").unwrap() + 4;
    let end = document.find("<!-- /agent:run").unwrap();
    &document[start..end]
}

#[test]
fn subject_token_reads_a_quoted_title() {
    let token = |text: &str| subject_token_parts(text).map(|t| (t.slug, t.title));
    assert_eq!(
        token(r#"approve it subject=#Billing:"Invoice export"."#),
        Some(("billing".to_string(), Some("Invoice export".to_string())))
    );
    assert_eq!(
        token("approve it subject=#billing"),
        Some(("billing".to_string(), None))
    );
    // The first title of a repeated slug is used.
    assert_eq!(
        token(r#"subject=#billing:"One" and subject=#billing:"Two""#),
        Some(("billing".to_string(), Some("One".to_string())))
    );
    // Text inside the quotes is never another token.
    assert_eq!(
        token(r#"subject=#billing:"see subject=#other""#),
        Some((
            "billing".to_string(),
            Some("see subject=#other".to_string())
        ))
    );
    // A `:` that opens no closed, valid title names no subject.
    for bad in [
        r#"subject=#billing:"Invoice export"#,
        r#"subject=#billing:"""#,
        r#"subject=#billing:"  ""#,
        r#"subject=#billing:"a [#x]""#,
        "subject=#billing:Invoice",
        "subject=#billing:",
        r#"subject=#billing:"a"b"#,
    ] {
        assert_eq!(token(bad), None, "{bad}");
    }
    assert_eq!(
        subject_token(r#"x subject=#billing:"Invoice export""#).as_deref(),
        Some("billing")
    );
}

#[test]
fn a_created_head_has_the_operator_shape() {
    assert_eq!(
        created_subject_head("invoice-export", None),
        "- ### Invoice export [#invoice-export]"
    );
    assert_eq!(
        created_subject_head("sdk_auth.v2", None),
        "- ### Sdk auth v2 [#sdk_auth.v2]"
    );
    assert_eq!(
        created_subject_head("billing", Some("Invoice export")),
        "- ### Invoice export [#billing]"
    );
}

/// Creation: a token naming no head writes the head right after the
/// origin's column-0 tree, below the rows that keep the origin's slot, with
/// the row nested under it. The title comes from the token, else the slug.
#[test]
fn a_token_naming_no_head_creates_it_after_the_origin_tree() {
    let updated = plan(
        &origin_queue(),
        ORIGIN,
        &[
            followup(r#"operator: approve the export subject=#billing:"Invoice export"."#),
            followup("operator: decide the name."),
            followup("operator: rotate the key subject=#key-rotation."),
        ],
    );
    assert_eq!(
        body(&updated),
        concat!(
            "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
            "- [#q-bbbb00000001] follow-up: operator: decide the name. [operator-verify]\n",
            "- ### Invoice export [#billing]\n",
            "  - [#q-bbbb00000001] follow-up: operator: approve the export subject=#billing:\"Invoice export\". [operator-verify]\n",
            "- ### Key rotation [#key-rotation]\n",
            "  - [#q-bbbb00000001] follow-up: operator: rotate the key subject=#key-rotation. [operator-verify]\n",
            "- later work\n",
        )
    );
    // Self-repair reads the created heads as live subjects and moves nothing.
    assert_eq!(group(&updated), updated);
}

/// A nested origin's head goes after the column-0 tree holding the origin,
/// never inside it: subjects do not nest.
#[test]
fn a_nested_origin_creates_the_head_after_its_column_zero_tree() {
    let document = queue(&format!(
        concat!(
            "- ### {pr12}\n",
            "  - %% feat(app): add the export %%\n",
            "  - #review [#q-1]\n",
            "- later work\n",
        ),
        pr12 = PR12,
    ));
    let row = "[#q-1] follow-up: operator: pick it subject=#billing. [operator-verify]";
    let updated = plan(&document, "#review [#q-1]", &[row.to_string()]);
    assert_eq!(
        body(&updated),
        format!(
            concat!(
                "- ### {pr12}\n",
                "  - %% feat(app): add the export %%\n",
                "  - #review [#q-1]\n",
                "- ### Billing [#billing]\n",
                "  - {row}\n",
                "- later work\n",
            ),
            pr12 = PR12,
            row = row,
        )
    );
}

/// A head with one ask is a subject head like any other: every reader finds
/// it with the placement detector.
#[test]
fn a_single_ask_created_head_is_a_live_subject() {
    let updated = plan(
        &origin_queue(),
        ORIGIN,
        &[followup(
            r#"operator: approve it subject=#billing:"Invoice export"."#,
        )],
    );
    let heads = live_subject_heads(body(&updated));
    assert_eq!(heads.len(), 1, "{heads:?}");
    assert_eq!(heads[0].slug, "billing");
    assert_eq!(heads[0].title, "Invoice export");
    let trees = subject_trees(body(&updated));
    assert_eq!(trees.len(), 1, "{trees:?}");
    assert_eq!(trees[0].live_asks, 1, "{trees:?}");
}

/// Idempotence: rows of one call naming one new slug share one head, and a
/// later call finds the live head and only adds its row.
#[test]
fn creation_is_idempotent() {
    let first = followup("operator: approve it subject=#billing.");
    let second = followup("operator: confirm it subject=#billing.");
    let once = plan(&origin_queue(), ORIGIN, &[first.clone(), second.clone()]);
    assert_eq!(once.matches("[#billing]").count(), 1, "{once}");
    assert!(
        once.contains(&format!(
            "- ### Billing [#billing]\n  - {first}\n  - {second}\n"
        )),
        "{once}"
    );
    let third = followup("operator: ship it subject=#billing.");
    let twice = plan(&once, ORIGIN, std::slice::from_ref(&third));
    assert_eq!(twice.matches("[#billing]").count(), 1, "{twice}");
    assert!(
        twice.contains(&format!("  - {second}\n  - {third}\n- later work")),
        "{twice}"
    );
    assert_eq!(group(&twice), twice);
}

/// Title edit: the rows stay, a later row naming the slug goes under the
/// edited head, and its token's title never rewrites the edited one.
#[test]
fn a_title_edit_keeps_the_rows_and_is_never_rewritten() {
    let created = plan(
        &origin_queue(),
        ORIGIN,
        &[followup(
            r#"operator: approve it subject=#billing:"Invoice export"."#,
        )],
    );
    let edited = created.replace(
        "- ### Invoice export [#billing]",
        "- ### Q1 invoices (finance) [#billing]",
    );
    assert_eq!(group(&edited), edited, "a title edit moves nothing");
    let later = followup(r#"operator: confirm it subject=#billing:"Invoice export"."#);
    let updated = plan(&edited, ORIGIN, std::slice::from_ref(&later));
    assert!(
        updated.contains("- ### Q1 invoices (finance) [#billing]\n"),
        "{updated}"
    );
    assert!(!updated.contains("### Invoice export"), "{updated}");
    assert!(
        updated.contains(&format!(
            "subject=#billing:\"Invoice export\". [operator-verify]\n  - {later}\n- later work"
        )),
        "{updated}"
    );
}

/// Slug edit: the nested rows stay, and a later row naming the old slug
/// follows the renamed head (placement and self-repair) while the head still
/// holds a row with the old token. After that the old slug creates a head.
#[test]
fn a_slug_edit_keeps_the_rows_and_the_old_slug_follows_the_head() {
    let created = plan(
        &origin_queue(),
        ORIGIN,
        &[followup("operator: approve it subject=#billing.")],
    );
    let renamed = created.replace("- ### Billing [#billing]", "- ### Billing [#invoices]");
    assert_eq!(group(&renamed), renamed, "a slug edit moves nothing");

    let old = followup("operator: confirm it subject=#billing.");
    let placed = plan(&renamed, ORIGIN, std::slice::from_ref(&old));
    assert!(!placed.contains("[#billing]"), "no second head: {placed}");
    assert!(
        placed.contains(&format!(
            "subject=#billing. [operator-verify]\n  - {old}\n- later work"
        )),
        "{placed}"
    );
    let new = followup("operator: ship it subject=#invoices.");
    let placed = plan(&renamed, ORIGIN, std::slice::from_ref(&new));
    assert!(
        placed.contains(&format!("  - {new}\n- later work")),
        "{placed}"
    );

    // Self-repair re-homes a column-0 row naming the old slug.
    let loose = renamed.replace(
        "- later work\n",
        "- 🙋 [#q-gone00000001] follow-up: operator: decide it subject=#billing. [operator-verify] [#q-7]\n- later work\n",
    );
    let repaired = group(&loose);
    assert!(
        repaired
            .contains("  - 🙋 [#q-gone00000001] follow-up: operator: decide it subject=#billing."),
        "{repaired}"
    );

    // Once the head holds no row with the old token, the old slug is new.
    let cleared = renamed.replace("subject=#billing.", "(moved).");
    let placed = plan(&cleared, ORIGIN, std::slice::from_ref(&old));
    assert!(
        placed.contains(&format!("- ### Billing [#billing]\n  - {old}\n")),
        "{placed}"
    );
    assert!(placed.contains("- ### Billing [#invoices]\n"), "{placed}");
}

/// No head is created for an ambiguous slug, and a struck head with the
/// slug is closed: a new row reopens the subject as a new head.
#[test]
fn ambiguous_slugs_create_nothing_and_a_struck_head_does_not_block() {
    let twins = queue(concat!(
        "- ### Billing [#billing]\n",
        "  - %% a %%\n",
        "- ### Billing again [#billing]\n",
        "  - %% b %%\n",
        "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
    ));
    let row = followup("operator: approve it subject=#billing.");
    let placed = plan(&twins, ORIGIN, std::slice::from_ref(&row));
    assert_eq!(placed.matches("[#billing]").count(), 2, "{placed}");
    assert!(
        placed.contains(&format!("[#q-bbbb00000001]\n- {row}\n")),
        "{placed}"
    );

    let renamed_twice = queue(concat!(
        "- ### One [#one]\n",
        "  - [#q-o1] follow-up: operator: a subject=#billing. [#q-a1]\n",
        "- ### Two [#two]\n",
        "  - [#q-o1] follow-up: operator: b subject=#billing. [#q-a2]\n",
        "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
    ));
    let placed = plan(&renamed_twice, ORIGIN, std::slice::from_ref(&row));
    assert!(!placed.contains("[#billing]"), "{placed}");

    let struck = queue(concat!(
        "- ### ~~Billing [#billing]~~\n",
        "  - %% closed %%\n",
        "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
    ));
    let placed = plan(&struck, ORIGIN, std::slice::from_ref(&row));
    assert!(
        placed.contains(&format!(
            "[#q-bbbb00000001]\n- ### Billing [#billing]\n  - {row}\n"
        )),
        "{placed}"
    );
}

/// Self-repair never writes a head.
#[test]
fn self_repair_never_creates_a_head() {
    let document = queue(concat!(
        "- ☑️ [#subagent:x#1] do the thing [#q-bbbb00000001]\n",
        "- 🙋 [#q-gone00000001] follow-up: operator: decide it subject=#billing. [operator-verify] [#q-7]\n",
    ));
    assert_eq!(group(&document), document);
}
