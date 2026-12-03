use super::*;

fn args(text: &str) -> Result<Vec<Arg>, ArgError> {
    let (parsed, _) = parse_arg_list(text);
    parsed
}

fn pos(value: &str) -> Arg {
    Arg {
        name: None,
        value: value.to_string(),
    }
}

fn named(name: &str, value: &str) -> Arg {
    Arg {
        name: Some(name.to_string()),
        value: value.to_string(),
    }
}

fn shape_of(defined: &'static [(&'static str, usize)]) -> impl Fn(&str) -> Option<MacroShape> {
    move |name| {
        defined
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, required)| MacroShape {
                binds_trailing_word: *required == 1,
            })
    }
}

fn params(sig: &str) -> Vec<Param> {
    parse_param_signature(sig).unwrap()
}

#[test]
fn hashtag_boundaries_skip_url_fragments_and_double_hashes() {
    assert_eq!(hashtag_end("#review now", 0), Some(7));
    assert_eq!(hashtag_end("do [#review]", 4), Some(11));
    assert_eq!(hashtag_end("page#review", 4), None);
    assert_eq!(hashtag_end("##review", 1), None);
    assert_eq!(hashtag_end("# heading", 0), None);
}

#[test]
fn named_arguments_with_spaces_need_no_quotes() {
    assert_eq!(
        args("foo=some text, bar=more text)"),
        Ok(vec![named("foo", "some text"), named("bar", "more text")])
    );
}

#[test]
fn values_are_trimmed_and_end_at_top_level_comma_or_paren() {
    assert_eq!(
        args("  200 ,  release-0.35  ) trailing"),
        Ok(vec![pos("200"), pos("release-0.35")])
    );
    let (_, end) = parse_arg_list("200, x) trailing");
    assert_eq!(&"200, x) trailing"[end..], " trailing");
}

#[test]
fn backtick_paren_and_bracket_spans_keep_a_value_whole() {
    assert_eq!(
        args("`a, b`, https://en.wikipedia.org/wiki/Rust_(programming_language), [a, b](url))"),
        Ok(vec![
            pos("`a, b`"),
            pos("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
            pos("[a, b](url)"),
        ])
    );
    assert_eq!(args("``a ` b``)"), Ok(vec![pos("``a ` b``")]));
    assert_eq!(args("[#an-id])"), Ok(vec![pos("[#an-id]")]));
}

#[test]
fn quoting_has_only_two_escapes_and_single_quotes_are_literal() {
    assert_eq!(
        args(r#""a, b \"c\" \\ C:\path", it's, say "hi" twice)"#),
        Ok(vec![
            pos(r#"a, b "c" \ C:\path"#),
            pos("it's"),
            pos(r#"say "hi" twice"#),
        ])
    );
    assert_eq!(args(r#"q="?ids=1,2")"#), Ok(vec![named("q", "?ids=1,2")]));
    assert_eq!(args(r#"q="")"#), Ok(vec![named("q", "")]));
}

#[test]
fn named_split_is_at_the_first_equals() {
    assert_eq!(args("q=a=b)"), Ok(vec![named("q", "a=b")]));
    assert_eq!(args("q = a )"), Ok(vec![named("q", "a")]));
}

#[test]
fn empty_call_is_zero_arguments() {
    assert_eq!(args(")"), Ok(vec![]));
    assert_eq!(args("  )"), Ok(vec![]));
}

#[test]
fn malformed_argument_lists_fail_closed() {
    assert_eq!(args("a, , b)"), Err(ArgError::EmptySlot));
    assert_eq!(args("a,)"), Err(ArgError::EmptySlot));
    assert_eq!(args("foo=)"), Err(ArgError::BareNamed("foo".into())));
    assert_eq!(
        args("to=main, 200)"),
        Err(ArgError::PositionalAfterNamed("200".into()))
    );
    assert_eq!(args("a"), Err(ArgError::Unclosed('(')));
    assert_eq!(args("a, b)\n)"), Ok(vec![pos("a"), pos("b")]));
    assert_eq!(args("a\nb)"), Err(ArgError::Unclosed('(')));
    assert_eq!(args("[a)"), Err(ArgError::StrayCloser(')')));
    assert_eq!(args("a])"), Err(ArgError::StrayCloser(']')));
    assert_eq!(args("[a"), Err(ArgError::Unclosed('[')));
    assert_eq!(args("\"a)"), Err(ArgError::Unclosed('"')));
    assert_eq!(args("`a)"), Err(ArgError::Unclosed('`')));
    assert_eq!(args("\"a\" b)"), Err(ArgError::TextAfterQuote));
}

#[test]
fn calls_need_a_touching_paren_and_a_defined_name() {
    let lookup = shape_of(&[("#port", 0)]);
    let text = "#port(200, to=x) and #455(see) and #port (200)";
    let calls = scan_calls(text, &lookup);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].text(text), "#port(200, to=x)");
    assert_eq!(
        calls[0].args,
        CallArgs::Parens(Ok(vec![pos("200"), named("to", "x")]))
    );
    assert_eq!(calls[1].text(text), "#port");
    assert!(matches!(
        &calls[1].args,
        CallArgs::Bare { trailing: Some(word) } if word.starts_with_paren
    ));
}

#[test]
fn argument_values_never_switch_on_macros() {
    let lookup = shape_of(&[("#port", 0), ("#auth", 0)]);
    let names = scan_calls("#port(note=see #auth)", &lookup)
        .into_iter()
        .map(|call| call.name)
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["#port"]);
    // A bound trailing word is part of the call too.
    let lookup = shape_of(&[("#fix", 1), ("#auth", 0)]);
    let names = scan_calls("#fix #auth", &lookup)
        .into_iter()
        .map(|call| call.name)
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["#fix"]);
}

#[test]
fn trailing_word_binds_one_required_parameter_and_strips_punctuation() {
    let lookup = shape_of(&[("#gh-fix", 1)]);
    let text = "#gh-fix https://github.com/o/r/issues/457: then more";
    let call = parse_call_at(text, 0, &lookup).unwrap();
    assert_eq!(
        call.text(text),
        "#gh-fix https://github.com/o/r/issues/457:"
    );
    let bound = bind(&params("url"), &call.args).unwrap();
    assert_eq!(bound[0].value, "https://github.com/o/r/issues/457");
}

#[test]
fn trailing_word_stays_prose_without_exactly_one_required_parameter() {
    let lookup = shape_of(&[("#review", 0)]);
    let text = "#review this change";
    let call = parse_call_at(text, 0, &lookup).unwrap();
    assert_eq!(call.text(text), "#review");
    assert_eq!(bind(&[], &call.args), Ok(vec![]));
    assert_eq!(
        bind(&params("to=main"), &call.args).unwrap()[0],
        Binding {
            name: "to".into(),
            value: "main".into(),
            from_default: true
        }
    );
    assert_eq!(
        bind(&params("a, b"), &call.args),
        Err(BindError::Missing("a".into()))
    );
}

#[test]
fn space_before_paren_does_not_bind_and_says_why() {
    let lookup = shape_of(&[("#adversarial", 1)]);
    let call = parse_call_at("#adversarial (200)", 0, &lookup).unwrap();
    assert_eq!(
        bind(&params("pr"), &call.args),
        Err(BindError::SpaceBeforeParen)
    );
}

#[test]
fn binding_fails_closed_on_every_argument_mismatch() {
    let p = params("pr, to=main");
    let call = |text: &str| {
        parse_call_at(text, 0, |_| Some(MacroShape::default()))
            .unwrap()
            .args
    };
    assert_eq!(
        bind(&p, &call("#port(200)")).unwrap(),
        vec![
            Binding {
                name: "pr".into(),
                value: "200".into(),
                from_default: false
            },
            Binding {
                name: "to".into(),
                value: "main".into(),
                from_default: true
            },
        ]
    );
    assert_eq!(
        bind(&p, &call("#port(to=x, pr=1)")).unwrap()[1].value,
        "x".to_string()
    );
    assert_eq!(
        bind(&p, &call("#port(1, nope=2)")),
        Err(BindError::Unknown("nope".into()))
    );
    assert_eq!(
        bind(&p, &call("#port(1, pr=2)")),
        Err(BindError::Duplicate("pr".into()))
    );
    assert_eq!(
        bind(&p, &call("#port(1, 2, 3)")),
        Err(BindError::TooMany { max: 2, given: 3 })
    );
    assert_eq!(
        bind(&p, &call("#port(to=x)")),
        Err(BindError::Missing("pr".into()))
    );
    assert_eq!(
        bind(&p, &call("#port")),
        Err(BindError::Missing("pr".into()))
    );
    assert_eq!(
        bind(&p, &call("#port(1, , 2)")),
        Err(BindError::Args(ArgError::EmptySlot))
    );
    assert_eq!(bind(&[], &call("#review(1)")), Err(BindError::NoParams));
    assert_eq!(bind(&[], &call("#review()")), Ok(vec![]));
}

#[test]
fn param_declarations_parse_from_lists_and_signatures() {
    let expected = vec![
        Param {
            name: "pr".into(),
            default: None,
        },
        Param {
            name: "to".into(),
            default: Some("main".into()),
        },
    ];
    assert_eq!(parse_param_signature("pr, to=main"), Ok(expected.clone()));
    assert_eq!(parse_param_entries(["pr", "to=main"]), Ok(expected));
    assert_eq!(
        parse_param_entries(["to=\"a, b\""]).unwrap()[0]
            .default
            .as_deref(),
        Some("a, b")
    );
    assert_eq!(parse_param_signature(""), Ok(vec![]));
}

#[test]
fn malformed_param_declarations_fail_closed() {
    assert_eq!(
        parse_param_entries(["9lives"]),
        Err(ParamError::Invalid("9lives".into()))
    );
    assert_eq!(
        parse_param_entries(["a, b"]),
        Err(ParamError::Invalid("a, b".into()))
    );
    assert_eq!(
        parse_param_signature("pr, pr"),
        Err(ParamError::Duplicate("pr".into()))
    );
    assert_eq!(
        parse_param_signature("to=main, pr"),
        Err(ParamError::RequiredAfterOptional("pr".into()))
    );
    assert_eq!(
        parse_param_entries(["to=main", "pr"]),
        Err(ParamError::RequiredAfterOptional("pr".into()))
    );
}

#[test]
fn param_display_round_trips_through_the_signature_parser() {
    let declared = vec![
        Param {
            name: "a".into(),
            default: None,
        },
        Param {
            name: "b".into(),
            default: Some("x, \"y\" \\ z".into()),
        },
        Param {
            name: "c".into(),
            default: Some("plain value".into()),
        },
    ];
    let signature = declared
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(signature, r#"a, b="x, \"y\" \\ z", c=plain value"#);
    assert_eq!(parse_param_signature(&signature), Ok(declared));
}

#[test]
fn templates_read_declared_placeholders_and_escaped_braces() {
    let p = params("pr, to=main");
    let pieces = parse_template("Cherry-pick {{pr}} onto {{ to }}; keep \\{{x}}", &p).unwrap();
    assert_eq!(
        pieces,
        vec![
            Piece::Text("Cherry-pick ".into()),
            Piece::Param("pr".into()),
            Piece::Text(" onto ".into()),
            Piece::Param("to".into()),
            Piece::Text("; keep {{x}}".into()),
        ]
    );
    assert_eq!(
        render_pieces(&pieces, true),
        "Cherry-pick {{pr}} onto {{to}}; keep \\{{x}}"
    );
    assert_eq!(
        parse_template("{{nope}}", &p),
        Err("undeclared placeholder `{{nope}}`".into())
    );
    assert_eq!(
        parse_template("{{step.check.tail}}", &p),
        Err("malformed placeholder `{{step.check.tail}}`".into())
    );
}

#[test]
fn instantiated_values_are_inert() {
    let p = params("note");
    let pieces = parse_template("Note: {{note}}", &p).unwrap();
    let bound = vec![Binding {
        name: "note".into(),
        value: "see #auth and {{note}}".into(),
        from_default: false,
    }];
    assert_eq!(instantiate(&pieces, &bound), "Note: see #auth and {{note}}");
}

#[test]
fn strip_call_heads_keeps_argument_ids() {
    assert_eq!(
        strip_call_heads("#adversarial(#an-id) [#b](x) #c"),
        " (#an-id) [#b](x) #c"
    );
}

#[test]
fn referenced_names_are_unique_and_skip_arguments() {
    let names = referenced_macro_names("#a(#b) #b #a", |name| ["#a", "#b"].contains(&name));
    assert_eq!(names, vec!["#a", "#b"]);
}
