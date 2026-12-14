use super::*;
use crate::queue_tree::{QueueTreeOptions, queue_tree};

/// One row per bucket: an operator decision and action carried by follow-up
/// rows (origin quote, `operator:` label, `[operator-verify]`), a third-party
/// wait, a blocked row, a running worker, queued agent work, a bare
/// pull-request URL titled by its `%%` note, and a struck row.
const DOC: &str = "\
<!-- agent:queue id=\"main\" -->
- ### ~~Ship the alpha build [#q-aaaaaaaaaaa1]~~
- ### 🙋 [#q-0000000000f0] follow-up: operator: decide whether to keep the legacy flag [operator-verify] [#q-aaaaaaaaaaa2]
- ### 🙋 [#q-0000000000f0] follow-up: operator: install the signing key on the build host [operator-verify] [#q-aaaaaaaaaaa3]
- ### 🙋 [#q-0000000000f0] follow-up: human (release manager): approve the release notes [operator-verify] [#q-aaaaaaaaaaa4]
- ### ⛔ ⟦blocked by prompt-blocker-0000000000b1⟧ Publish the package to the registry [#q-aaaaaaaaaaa5]
- ### 🚧 [#subagent:docs#1] Build the documentation site [#q-aaaaaaaaaaa6]
- ### 📥 Refresh the changelog for https://github.com/example/widgets/issues/7 [#q-aaaaaaaaaaa7]
- ### https://github.com/example/widgets/pull/42
  - %% Add a retry to the fetch client %%
<!-- /agent:queue -->
";

fn rows() -> Vec<CompactRow> {
    let tree = queue_tree(DOC, &QueueTreeOptions::default()).unwrap();
    compact_rows(DOC, &tree)
}

fn row(id: &str) -> CompactRow {
    rows()
        .into_iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("no row {id}: {:#?}", rows()))
}

fn render(options: CompactOptions) -> String {
    let tree = queue_tree(DOC, &QueueTreeOptions::default()).unwrap();
    render_compact(DOC, &tree, &options)
}

#[test]
fn follow_up_boilerplate_is_dropped_and_the_own_id_is_kept() {
    let decide = row("q-aaaaaaaaaaa2");
    assert_eq!(decide.lens, Lens::Decide);
    assert_eq!(decide.owner, Owner::You);
    assert_eq!(decide.text, "decide whether to keep the legacy flag");
    let action = row("q-aaaaaaaaaaa3");
    assert_eq!(action.lens, Lens::Do);
    assert_eq!(action.text, "install the signing key on the build host");
    // The origin's id never names a row.
    assert!(rows().iter().all(|row| row.id != "q-0000000000f0"));
}

#[test]
fn owner_letters_follow_who_owes_the_next_step() {
    let others = row("q-aaaaaaaaaaa4");
    assert_eq!(others.lens, Lens::Others);
    assert_eq!(others.owner.letter(), 'H');
    assert_eq!(others.text, "release manager: approve the release notes");
    assert_eq!(others.person, "release manager");
    assert_eq!(row("q-aaaaaaaaaaa5").owner.letter(), 'A');
    assert_eq!(row("q-aaaaaaaaaaa6").owner.letter(), 'W');
    assert_eq!(row("q-aaaaaaaaaaa7").owner.letter(), 'A');
    assert_eq!(row("q-aaaaaaaaaaa1").owner.letter(), '-');
}

#[test]
fn github_urls_shorten_and_a_bare_url_reads_its_note_title() {
    assert_eq!(
        row("q-aaaaaaaaaaa7").text,
        "Refresh the changelog for widgets#7"
    );
    let bare = rows()
        .into_iter()
        .find(|row| row.text.starts_with("widgets#42"))
        .expect("bare PR URL row");
    assert_eq!(bare.text, "widgets#42 Add a retry to the fetch client");
    // An id-less row is named by its line.
    assert_eq!(bare.id, "L9");
    assert_eq!(
        shorten_github_urls(
            "see https://github.com/o/r/pull/5#discussion_r1, and `https://github.com/o/r/pull/6`"
        ),
        "see r#5, and `https://github.com/o/r/pull/6`"
    );
}

#[test]
fn a_blocked_row_names_its_blocker_without_repeating_blocked() {
    assert_eq!(
        row("q-aaaaaaaaaaa5").text,
        "by [#prompt-blocker-0000000000b1]: Publish the package to the registry"
    );
    // A running row keeps the worker that holds it.
    assert_eq!(
        row("q-aaaaaaaaaaa6").text,
        "Build the documentation site (owner `subagent:docs#1`)"
    );
}

#[test]
fn rows_fit_the_width_with_the_id_last() {
    let text = render(CompactOptions {
        width: 56,
        ..CompactOptions::default()
    });
    for line in text.lines().filter(|line| line.contains("q-aaaa")) {
        assert_eq!(line.width(), 56, "{line:?}");
        assert!(
            line.trim_end()
                .ends_with(|c: char| c.is_ascii_alphanumeric())
        );
    }
    let long = CompactRow {
        text: "a".repeat(200),
        ..row("q-aaaaaaaaaaa3")
    };
    let rendered = render_row(&long, 56);
    assert_eq!(rendered.width(), 56);
    assert!(rendered.ends_with(" q-aaaaaaaaaaa3"), "{rendered}");
    assert!(rendered.contains("a… q-aaaaaaaaaaa3") || rendered.contains("…"));
}

#[test]
fn default_view_groups_live_rows_by_state() {
    let text = render(CompactOptions::default());
    let headings = text
        .lines()
        .filter(|line| line.starts_with("▾ "))
        .collect::<Vec<_>>();
    assert_eq!(
        headings,
        [
            "▾ Decide (1)",
            "▾ Do (1)",
            "▾ Waiting on others (1)",
            "▾ Blocked (1)",
            "▾ Running (1)",
            "▾ Open (2)",
        ],
        "{text}"
    );
    assert!(
        text.starts_with("7 rows: 1 decide · 1 do · 1 others · 1 blocked · 1 running · 2 open\n")
    );
    assert!(text.contains(OWNER_LEGEND));
    // Closed rows only when asked for.
    assert!(!text.contains("q-aaaaaaaaaaa1"));
    let done = render(CompactOptions {
        states: vec![Lens::Done],
        ..CompactOptions::default()
    });
    assert!(done.contains("q-aaaaaaaaaaa1"), "{done}");
}

#[test]
fn mine_lists_only_the_operators_rows() {
    let text = render(CompactOptions {
        mine: true,
        ..CompactOptions::default()
    });
    assert!(text.starts_with("2 rows: 1 decide · 1 do\n"), "{text}");
    assert!(text.contains("q-aaaaaaaaaaa2") && text.contains("q-aaaaaaaaaaa3"));
    assert!(!text.contains("q-aaaaaaaaaaa4"));
}

#[test]
fn state_filter_accepts_buckets_and_aliases() {
    assert_eq!(
        Lens::parse("waiting"),
        Some(vec![Lens::Decide, Lens::Do, Lens::Others])
    );
    assert_eq!(Lens::parse("Blocked"), Some(vec![Lens::Blocked]));
    assert_eq!(Lens::parse("bogus"), None);
    let text = render(CompactOptions {
        states: vec![Lens::Blocked, Lens::Running],
        ..CompactOptions::default()
    });
    assert!(
        text.starts_with("2 rows: 1 blocked · 1 running\n"),
        "{text}"
    );
}

#[test]
fn group_by_blocker_queue_and_person() {
    let blocker = render(CompactOptions {
        group_by: GroupBy::Blocker,
        ..CompactOptions::default()
    });
    let headings = blocker
        .lines()
        .filter(|line| line.starts_with("▾ "))
        .collect::<Vec<_>>();
    assert_eq!(
        headings,
        [
            "▾ blocked by [#prompt-blocker-0000000000b1] (1)",
            "▾ not blocked (6)"
        ],
        "{blocker}"
    );
    let queue = render(CompactOptions {
        group_by: GroupBy::Queue,
        ..CompactOptions::default()
    });
    assert!(queue.contains("▾ queue main (7)\n"), "{queue}");
    let person = render(CompactOptions {
        group_by: GroupBy::Person,
        ..CompactOptions::default()
    });
    let headings = person
        .lines()
        .filter(|line| line.starts_with("▾ "))
        .collect::<Vec<_>>();
    assert_eq!(
        headings,
        [
            "▾ you (2)",
            "▾ release manager (1)",
            "▾ agent (3)",
            "▾ worker (1)"
        ],
        "{person}"
    );
    assert_eq!(GroupBy::parse("person"), Some(GroupBy::Person));
    assert_eq!(GroupBy::parse("bogus"), None);
}

#[test]
fn limit_caps_each_group_and_keeps_the_count() {
    let text = render(CompactOptions {
        limit: Some(1),
        ..CompactOptions::default()
    });
    assert!(text.contains("▾ Open (2)\n"), "{text}");
    assert!(text.contains("  +1 more\n"), "{text}");
    assert!(text.contains("q-aaaaaaaaaaa7"));
    assert!(!text.contains("widgets#42"), "{text}");
}

#[test]
fn queue_tree_text_view_is_unchanged_by_the_condensed_view() {
    // The default `queue tree` text still leads with the summary and a
    // `queue <id>` line, one `L<line>` row per node.
    let tree = queue_tree(DOC, &QueueTreeOptions::default()).unwrap();
    let text = crate::queue_tree::render_text(&tree);
    assert!(text.lines().nth(1) == Some("queue main"), "{text}");
    assert!(
        text.contains("   L2   ✓ done · Ship the alpha build"),
        "{text}"
    );
}
