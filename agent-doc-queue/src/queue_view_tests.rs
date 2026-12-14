use super::*;
use crate::queue_tree_compact::render_compact;

/// A pull-request head with two rows nested under it (an operator decision
/// and an operator action), a running worker, queued agent work, and a struck
/// row.
const DOC: &str = "\
# Plan

<!-- agent:queue id=\"main\" -->
- ### ~~Ship the alpha build [#q-aaaaaaaaaaa1]~~
- ### https://github.com/example/widgets/pull/42
  - %% Add a retry to the fetch client %%
  - 🙋 [#q-0000000000f0] follow-up: operator: decide whether to keep the legacy flag [operator-verify] [#q-aaaaaaaaaaa2]
  - 🙋 [#q-0000000000f0] follow-up: operator: install the signing key on the build host [operator-verify] [#q-aaaaaaaaaaa3]
- ### 🚧 [#subagent:docs#1] Build the documentation site [#q-aaaaaaaaaaa6]
- ### 📥 Refresh the changelog [#q-aaaaaaaaaaa7]
<!-- /agent:queue -->
";

fn view(request: &LensRequest) -> QueueView {
    queue_view(DOC, &request.compact_options(DEFAULT_WIDTH).unwrap()).unwrap()
}

fn row<'a>(view: &'a QueueView, id: &str) -> &'a QueueViewLine {
    view.lines
        .iter()
        .find(|line| line.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no row {id}: {:#?}", view.lines))
}

#[test]
fn the_view_text_is_the_compact_tree_text() {
    for request in [
        LensRequest::default(),
        LensRequest {
            mine: true,
            ..LensRequest::default()
        },
        LensRequest {
            states: vec!["all".to_string()],
            group_by: Some("person".to_string()),
            limit: Some(1),
            width: Some(48),
            ..LensRequest::default()
        },
    ] {
        let options = request.compact_options(DEFAULT_WIDTH).unwrap();
        let tree = queue_tree(DOC, &QueueTreeOptions::default()).unwrap();
        let view = queue_view(DOC, &options).unwrap();
        assert_eq!(
            view.text,
            render_compact(DOC, &tree, &options),
            "{request:?}"
        );
        let joined = view
            .lines
            .iter()
            .map(|line| format!("{}\n", line.text))
            .collect::<String>();
        assert_eq!(view.text, joined, "the lines are the text, line for line");
    }
}

#[test]
fn each_line_names_its_kind_and_only_a_row_is_a_jump_target() {
    let view = view(&LensRequest::default());
    assert_eq!(view.lines[0].kind, CompactLineKind::Summary);
    assert_eq!(view.lines[1].kind, CompactLineKind::Legend);
    assert_eq!(view.lines[2].kind, CompactLineKind::Group);
    for line in &view.lines {
        assert_eq!(
            line.line.is_some(),
            line.kind == CompactLineKind::Row,
            "{line:?}"
        );
        assert_eq!(
            line.id.is_some(),
            line.kind == CompactLineKind::Row,
            "{line:?}"
        );
    }
    let running = row(&view, "q-aaaaaaaaaaa6");
    assert_eq!(running.line, Some(9));
    assert!(
        DOC.lines()
            .nth(8)
            .unwrap()
            .contains("Build the documentation site")
    );
}

#[test]
fn a_row_nested_under_another_row_is_its_own_line_with_its_own_target() {
    let view = view(&LensRequest::default());
    let decide = row(&view, "q-aaaaaaaaaaa2");
    assert_eq!(decide.line, Some(7));
    assert!(
        decide
            .text
            .contains("decide whether to keep the legacy flag"),
        "{decide:?}"
    );
    assert!(!decide.text.contains("follow-up:"), "{decide:?}");
    let action = row(&view, "q-aaaaaaaaaaa3");
    assert_eq!(action.line, Some(8));
    // The head they are nested under is still listed, at its own line.
    let head = view
        .lines
        .iter()
        .find(|line| line.text.contains("widgets#42"))
        .expect("the pull-request head row");
    assert_eq!(head.line, Some(5));
    // `--mine` keeps the nested operator rows and drops the head and the rest.
    let mine = super::view_lines_for_test(
        DOC,
        &LensRequest {
            mine: true,
            ..LensRequest::default()
        },
    );
    let rows = mine
        .iter()
        .filter(|line| line.kind == CompactLineKind::Row)
        .map(|line| line.line.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows, vec![7, 8]);
}

#[test]
fn a_limit_adds_a_more_line_that_is_not_a_target() {
    let view = view(&LensRequest {
        mine: true,
        group_by: Some("person".to_string()),
        limit: Some(1),
        ..LensRequest::default()
    });
    let more = view
        .lines
        .iter()
        .find(|line| line.kind == CompactLineKind::More)
        .expect("a +N more line");
    assert!(more.text.contains("+1 more"), "{more:?}");
    assert_eq!(more.line, None);
    // A limit of zero is no limit.
    let unlimited = super::view_lines_for_test(
        DOC,
        &LensRequest {
            mine: true,
            limit: Some(0),
            ..LensRequest::default()
        },
    );
    assert!(
        unlimited
            .iter()
            .all(|line| line.kind != CompactLineKind::More)
    );
}

#[test]
fn the_width_fits_every_row() {
    use unicode_width::UnicodeWidthStr;
    let view = view(&LensRequest {
        width: Some(40),
        ..LensRequest::default()
    });
    for line in view
        .lines
        .iter()
        .filter(|line| line.kind == CompactLineKind::Row)
    {
        assert!(
            line.text.width() <= 40,
            "{:?} is {} wide",
            line.text,
            line.text.width()
        );
    }
}

#[test]
fn editor_options_parse_and_reject_what_they_do_not_know() {
    assert_eq!(LensRequest::from_json("").unwrap(), LensRequest::default());
    assert_eq!(
        LensRequest::from_json("{}").unwrap(),
        LensRequest::default()
    );
    let request = LensRequest::from_json(
        r#"{"mine":true,"states":["waiting","running"],"group_by":"queue","limit":5,"width":52}"#,
    )
    .unwrap();
    let options = request.compact_options(DEFAULT_WIDTH).unwrap();
    assert!(options.mine);
    assert_eq!(
        options.states,
        vec![Lens::Decide, Lens::Do, Lens::Others, Lens::Running]
    );
    assert_eq!(options.group_by, GroupBy::Queue);
    assert_eq!(options.limit, Some(5));
    assert_eq!(options.width, 52);

    assert!(LensRequest::from_json(r#"{"colour":"blue"}"#).is_err());
    let unknown_state = LensRequest {
        states: vec!["sideways".to_string()],
        ..LensRequest::default()
    };
    let error = unknown_state
        .compact_options(DEFAULT_WIDTH)
        .unwrap_err()
        .to_string();
    assert!(error.contains("unknown --state sideways"), "{error}");
    let unknown_group = LensRequest {
        group_by: Some("colour".to_string()),
        ..LensRequest::default()
    };
    assert!(unknown_group.compact_options(DEFAULT_WIDTH).is_err());
}

#[test]
fn every_choice_an_editor_offers_is_a_value_the_lens_accepts() {
    for choice in state_choices() {
        assert!(
            Lens::parse(&choice.value).is_some(),
            "state {}",
            choice.value
        );
    }
    for choice in group_by_choices() {
        assert!(
            GroupBy::parse(&choice.value).is_some(),
            "group by {}",
            choice.value
        );
    }
    for choice in limit_choices() {
        choice.value.parse::<usize>().unwrap();
    }
    // The first choice of each control is the lens an empty request gets.
    let defaults = LensRequest::default()
        .compact_options(DEFAULT_WIDTH)
        .unwrap();
    let first = LensRequest {
        states: vec![state_choices()[0].value.clone()],
        group_by: Some(group_by_choices()[0].value.clone()),
        limit: limit_choices()[0].value.parse().ok(),
        ..LensRequest::default()
    };
    let tree = queue_tree(DOC, &QueueTreeOptions::default()).unwrap();
    assert_eq!(
        render_compact(DOC, &tree, &first.compact_options(DEFAULT_WIDTH).unwrap()),
        render_compact(DOC, &tree, &defaults)
    );
}

#[test]
fn the_json_carries_lines_text_and_choices() {
    let json = queue_view_json(DOC, r#"{"mine":true,"width":60}"#).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(
        value["text"].as_str().unwrap().starts_with("2 rows"),
        "{json}"
    );
    let rows = value["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|line| line["kind"] == "row")
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["line"], 7);
    assert_eq!(rows[0]["id"], "q-aaaaaaaaaaa2");
    assert_eq!(value["lines"][0]["kind"], "summary");
    assert!(value["lines"][0].get("line").is_none());
    assert_eq!(value["states"][0]["value"], "live");
    assert_eq!(value["group_bys"][0]["label"], "By state");
    assert_eq!(value["limits"][0]["value"], "0");
    assert!(queue_view_json(DOC, "not json").is_err());
    assert!(queue_view_json(DOC, r#"{"states":["sideways"]}"#).is_err());
}

#[test]
fn a_document_without_a_queue_is_an_empty_view() {
    let view = queue_view("# Notes\n", &CompactOptions::default()).unwrap();
    assert_eq!(view.text, "0 rows\n");
    assert_eq!(view.lines.len(), 1);
    assert_eq!(view.lines[0].kind, CompactLineKind::Summary);
}
