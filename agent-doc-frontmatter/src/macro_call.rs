//! Macro call grammar shared by every `#name` scanner (`specs/macros.md`).
//!
//! A prompt preset is a macro. This module is the one parser for:
//! - `#name` tokens and their boundaries ([`hashtag_end`]);
//! - `#name(args)` calls, positional then named `k=v` arguments, quoting,
//!   and the backtick / `()` / `[]` spans that keep a value whole
//!   ([`parse_call_at`], [`scan_calls`], [`parse_arg_list`]);
//! - the `#name word` trailing-word form;
//! - parameter declarations, from a `params:` list or an inline signature
//!   ([`parse_param_entries`], [`parse_param_signature`]);
//! - binding a call's arguments to parameters ([`bind`]);
//! - `{{param}}` placeholders in a body ([`parse_template`]).
//!
//! Everything here is pure text processing. Resolution against a preset map
//! lives in [`crate::frontmatter::PromptPresets`].

use std::fmt;

/// A macro-name character: `A-Z a-z 0-9 - _`.
pub fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
}

/// A parameter or named-argument identifier: a letter or `_`, then name
/// characters.
pub fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(is_name_char)
}

/// End byte of the `#name` token starting at byte `pos`, if one starts there.
///
/// A token is `#` followed by at least one name character. The `#` must not
/// follow a name character or another `#`, so `page#review` and `##review`
/// are not tokens.
pub fn hashtag_end(text: &str, pos: usize) -> Option<usize> {
    if !text.is_char_boundary(pos) || !text[pos..].starts_with('#') {
        return None;
    }
    if let Some(prev) = text[..pos].chars().next_back()
        && (is_name_char(prev) || prev == '#')
    {
        return None;
    }
    let name_len: usize = text[pos + 1..]
        .chars()
        .take_while(|ch| is_name_char(*ch))
        .map(char::len_utf8)
        .sum();
    (name_len > 0).then_some(pos + 1 + name_len)
}

/// One argument of a call: named (`k=v`) or positional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg {
    pub name: Option<String>,
    pub value: String,
}

/// Why an argument list does not parse. Every case fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgError {
    /// An opening `(`, `[`, `"`, or backtick run is not closed on the line.
    Unclosed(char),
    /// A `]` or `)` that closes nothing open at its depth.
    StrayCloser(char),
    /// An empty slot: `a, , b`, or a trailing `a,`.
    EmptySlot,
    /// A bare `name=` with no value.
    BareNamed(String),
    /// A positional argument after a named one.
    PositionalAfterNamed(String),
    /// Text between a closing `"` and the next `,` or `)`.
    TextAfterQuote,
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unclosed(ch) => write!(f, "unclosed `{ch}` in the argument list"),
            Self::StrayCloser(ch) => write!(f, "stray `{ch}` in the argument list"),
            Self::EmptySlot => write!(f, "empty argument slot"),
            Self::BareNamed(name) => write!(
                f,
                "`{name}=` has no value (write `{name}=\"\"` for an empty value)"
            ),
            Self::PositionalAfterNamed(value) => write!(
                f,
                "positional argument `{value}` follows a named argument; positional arguments come first"
            ),
            Self::TextAfterQuote => write!(f, "text after a closing `\"`"),
        }
    }
}

/// Parse the argument list that starts right after a `(`.
///
/// Returns the arguments and the byte offset, within `text`, just past the
/// closing `)`. On error, the offset is the end of the line (or of `text`),
/// so a caller can skip the would-be arguments as inert text.
pub fn parse_arg_list(text: &str) -> (Result<Vec<Arg>, ArgError>, usize) {
    let line_end = text.find('\n').unwrap_or(text.len());
    match parse_arg_list_inner(&text[..line_end]) {
        Ok((args, end)) => (Ok(args), end),
        Err(err) => (Err(err), line_end),
    }
}

fn parse_arg_list_inner(line: &str) -> Result<(Vec<Arg>, usize), ArgError> {
    let mut args: Vec<Arg> = Vec::new();
    let mut seen_named = false;
    let mut pos = 0usize;
    loop {
        let (slot, terminator, next) = parse_slot(line, pos)?;
        let is_first_and_last = args.is_empty() && terminator == ')';
        match slot {
            Slot::Empty if is_first_and_last => return Ok((args, next)),
            Slot::Empty => return Err(ArgError::EmptySlot),
            Slot::Value {
                name: Some(name),
                value: None,
            } => {
                return Err(ArgError::BareNamed(name));
            }
            Slot::Value { name, value } => {
                let value = value.unwrap_or_default();
                if name.is_some() {
                    seen_named = true;
                } else if seen_named {
                    return Err(ArgError::PositionalAfterNamed(value));
                }
                args.push(Arg { name, value });
            }
        }
        if terminator == ')' {
            return Ok((args, next));
        }
        pos = next;
    }
}

enum Slot {
    Empty,
    /// `value` is `None` only for a bare `name=`.
    Value {
        name: Option<String>,
        value: Option<String>,
    },
}

/// Parse one slot starting at `pos`. Returns the slot, its terminator (`,`
/// or `)`), and the offset just past the terminator.
fn parse_slot(line: &str, pos: usize) -> Result<(Slot, char, usize), ArgError> {
    let start = skip_ws(line, pos);
    let (name, value_start) = match named_prefix(&line[start..]) {
        Some((name, len)) => (Some(name.to_string()), skip_ws(line, start + len)),
        None => (None, start),
    };
    let rest = &line[value_start..];
    if rest.starts_with('"') {
        let (value, after_quote) = parse_quoted(line, value_start)?;
        let after = skip_ws(line, after_quote);
        return match line[after..].chars().next() {
            Some(term @ (',' | ')')) => Ok((
                Slot::Value {
                    name,
                    value: Some(value),
                },
                term,
                after + 1,
            )),
            Some(_) => Err(ArgError::TextAfterQuote),
            None => Err(ArgError::Unclosed('(')),
        };
    }
    let (end, term) = scan_unquoted(line, value_start)?;
    let raw = line[value_start..end].trim();
    let slot = match (name, raw.is_empty()) {
        (None, true) => Slot::Empty,
        (Some(name), true) => Slot::Value {
            name: Some(name),
            value: None,
        },
        (name, false) => Slot::Value {
            name,
            value: Some(raw.to_string()),
        },
    };
    Ok((slot, term, end + 1))
}

fn skip_ws(line: &str, pos: usize) -> usize {
    pos + line[pos..]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .map(char::len_utf8)
        .sum::<usize>()
}

/// `identifier =` at the start of `text`: the identifier and the byte length
/// through the `=`.
fn named_prefix(text: &str) -> Option<(&str, usize)> {
    let ident_len: usize = text
        .chars()
        .take_while(|ch| is_name_char(*ch))
        .map(char::len_utf8)
        .sum();
    let ident = &text[..ident_len];
    if !is_identifier(ident) {
        return None;
    }
    let after = skip_ws(text, ident_len);
    text[after..].starts_with('=').then_some((ident, after + 1))
}

/// A `"..."` value starting at `pos` (on the `"`). Only `\"` and `\\` are
/// escapes. Returns the value and the offset past the closing quote.
fn parse_quoted(line: &str, pos: usize) -> Result<(String, usize), ArgError> {
    let mut value = String::new();
    let mut chars = line[pos + 1..].char_indices().peekable();
    while let Some((offset, ch)) = chars.next() {
        match ch {
            '"' => return Ok((value, pos + 1 + offset + 1)),
            '\\' if matches!(chars.peek(), Some((_, '"' | '\\'))) => {
                let (_, escaped) = chars.next().expect("peeked");
                value.push(escaped);
            }
            other => value.push(other),
        }
    }
    Err(ArgError::Unclosed('"'))
}

/// Scan an unquoted value from `pos` to its top-level `,` or `)`. Returns the
/// terminator's offset and the terminator.
fn scan_unquoted(line: &str, pos: usize) -> Result<(usize, char), ArgError> {
    let mut stack: Vec<char> = Vec::new();
    let bytes = line.as_bytes();
    let mut i = pos;
    while i < line.len() {
        let ch = line[i..].chars().next().expect("in bounds");
        match ch {
            '`' => {
                let run = bytes[i..].iter().take_while(|b| **b == b'`').count();
                i = closing_backtick_run(line, i + run, run).ok_or(ArgError::Unclosed('`'))?;
                continue;
            }
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            ')' | ']' => match stack.last() {
                Some(expected) if *expected == ch => {
                    stack.pop();
                }
                None if ch == ')' => return Ok((i, ')')),
                _ => return Err(ArgError::StrayCloser(ch)),
            },
            ',' if stack.is_empty() => return Ok((i, ',')),
            _ => {}
        }
        i += ch.len_utf8();
    }
    Err(ArgError::Unclosed(match stack.last() {
        Some(')') | None => '(',
        Some(_) => '[',
    }))
}

/// Offset just past the next run of exactly `run` backticks at or after `from`.
fn closing_backtick_run(line: &str, from: usize, run: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let len = bytes[i..].iter().take_while(|b| **b == b'`').count();
            if len == run {
                return Some(i + len);
            }
            i += len;
        } else {
            i += 1;
        }
    }
    None
}

/// A word after a bare `#name`, for the trailing-word form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrailingWord {
    /// The word with one trailing run of `:`, `,`, `;`, `.` stripped.
    pub word: String,
    /// The raw word starts with `(`: the operator probably meant a call and
    /// typed a space before the parenthesis.
    pub starts_with_paren: bool,
    /// Byte offset just past the raw word.
    pub end: usize,
}

/// How a call passes its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallArgs {
    /// `#name`, with the following word when one exists on the same line.
    Bare { trailing: Option<TrailingWord> },
    /// `#name(...)`.
    Parens(Result<Vec<Arg>, ArgError>),
}

/// One macro invocation found in text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroCall {
    /// The token as written, including `#`.
    pub name: String,
    pub start: usize,
    /// End of the call: past `)` for a call, past the name for a bare token,
    /// past the trailing word when the macro binds it (see [`MacroShape`]).
    pub end: usize,
    pub args: CallArgs,
}

impl MacroCall {
    /// The call exactly as written in `source`.
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.start..self.end]
    }
}

/// What a scanner needs to know about a defined macro.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MacroShape {
    /// Exactly one required parameter: a bare `#name word` binds the word,
    /// and the word is part of the call (never scanned as a macro itself).
    pub binds_trailing_word: bool,
}

impl MacroShape {
    pub fn of(params: &[Param]) -> Self {
        Self {
            binds_trailing_word: params.iter().filter(|p| p.default.is_none()).count() == 1,
        }
    }
}

/// Parse a call to a defined macro at byte `pos`. `lookup` returns the shape
/// of a defined macro name (as written, including `#`) and `None` for an
/// undefined name, which is plain text.
pub fn parse_call_at(
    text: &str,
    pos: usize,
    lookup: impl Fn(&str) -> Option<MacroShape>,
) -> Option<MacroCall> {
    let name_end = hashtag_end(text, pos)?;
    let name = &text[pos..name_end];
    let shape = lookup(name)?;
    if text[name_end..].starts_with('(') {
        let (args, len) = parse_arg_list(&text[name_end + 1..]);
        return Some(MacroCall {
            name: name.to_string(),
            start: pos,
            end: name_end + 1 + len,
            args: CallArgs::Parens(args),
        });
    }
    let trailing = trailing_word(text, name_end);
    let end = match &trailing {
        Some(word) if shape.binds_trailing_word && !word.starts_with_paren => word.end,
        _ => name_end,
    };
    Some(MacroCall {
        name: name.to_string(),
        start: pos,
        end,
        args: CallArgs::Bare { trailing },
    })
}

fn trailing_word(text: &str, name_end: usize) -> Option<TrailingWord> {
    let rest = &text[name_end..];
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let start = skip_ws(text, name_end);
    let len: usize = text[start..]
        .chars()
        .take_while(|ch| !ch.is_whitespace())
        .map(char::len_utf8)
        .sum();
    let raw = &text[start..start + len];
    let word = raw.trim_end_matches([':', ',', ';', '.']);
    (!word.is_empty()).then(|| TrailingWord {
        word: word.to_string(),
        starts_with_paren: raw.starts_with('('),
        end: start + len,
    })
}

/// Every call to a defined macro in `text`, in source order.
///
/// A call's argument list and a bound trailing word are skipped, so a `#name`
/// inside an argument value is never reported (argument values are inert).
pub fn scan_calls(text: &str, lookup: impl Fn(&str) -> Option<MacroShape>) -> Vec<MacroCall> {
    scan_calls_where(text, lookup, |_| true)
}

/// [`scan_calls`] restricted to `#` positions `live` accepts (for example,
/// outside quoted or code spans a caller has masked).
pub fn scan_calls_where(
    text: &str,
    lookup: impl Fn(&str) -> Option<MacroShape>,
    live: impl Fn(usize) -> bool,
) -> Vec<MacroCall> {
    let mut calls = Vec::new();
    let mut pos = 0usize;
    while let Some(found) = text[pos..].find('#') {
        let at = pos + found;
        if live(at)
            && let Some(call) = parse_call_at(text, at, &lookup)
        {
            pos = call.end.max(at + 1);
            calls.push(call);
            continue;
        }
        pos = at + 1;
    }
    calls
}

/// Every `#name` token `is_macro` accepts, deduplicated in first-seen order.
/// Argument values of those calls are skipped.
pub fn referenced_macro_names(text: &str, is_macro: impl Fn(&str) -> bool) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for call in scan_calls(text, |name| is_macro(name).then(MacroShape::default)) {
        if !names.contains(&call.name) {
            names.push(call.name);
        }
    }
    names
}

/// Remove every `#name` that is directly followed by `(`, keeping the
/// parenthesized arguments.
///
/// `do`-target extraction uses this: a call head such as
/// `#adversarial(#an-id)` names a macro, not tracked work, while the ids in
/// its arguments are still references.
pub fn strip_call_heads(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    while let Some(found) = text[pos..].find('#') {
        let at = pos + found;
        out.push_str(&text[pos..at]);
        match hashtag_end(text, at) {
            Some(end) if text[end..].starts_with('(') => {
                out.push(' ');
                pos = end;
            }
            _ => {
                out.push('#');
                pos = at + 1;
            }
        }
    }
    out.push_str(&text[pos..]);
    out
}

/// One declared parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    /// `None` for a required parameter.
    pub default: Option<String>,
}

impl fmt::Display for Param {
    /// `name`, or `name=default` with the default quoted when it needs it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.default {
            None => f.write_str(&self.name),
            Some(default) => write!(f, "{}={}", self.name, quote_value_if_needed(default)),
        }
    }
}

/// `value` as an argument literal: unchanged when it parses back as itself,
/// otherwise `"..."` with `\"` and `\\` escaped.
pub fn quote_value_if_needed(value: &str) -> String {
    let probe = format!("{value})");
    let plain = !value.is_empty()
        && value.trim() == value
        && !value.starts_with('"')
        && named_prefix(value).is_none()
        && matches!(parse_arg_list(&probe), (Ok(args), end)
            if end == probe.len() && args.len() == 1 && args[0].value == value);
    if plain {
        value.to_string()
    } else {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Why a parameter declaration is malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamError {
    /// An entry is not `name` or `name=default`.
    Invalid(String),
    /// A name appears twice.
    Duplicate(String),
    /// A required parameter follows one with a default.
    RequiredAfterOptional(String),
    /// The signature's argument list does not parse.
    Args(ArgError),
}

impl fmt::Display for ParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(entry) => write!(
                f,
                "parameter `{entry}` is not `name` or `name=default` (a name starts with a letter or `_`)"
            ),
            Self::Duplicate(name) => write!(f, "parameter `{name}` is declared twice"),
            Self::RequiredAfterOptional(name) => write!(
                f,
                "required parameter `{name}` follows a parameter with a default"
            ),
            Self::Args(err) => write!(f, "{err}"),
        }
    }
}

/// Parameters from an inline signature, the text inside `#name(...)`.
pub fn parse_param_signature(signature: &str) -> Result<Vec<Param>, ParamError> {
    let probe = format!("{signature})");
    let args = match parse_arg_list(&probe) {
        (Ok(args), end) if end == probe.len() => args,
        (Ok(_), _) => return Err(ParamError::Args(ArgError::StrayCloser(')'))),
        (Err(ArgError::PositionalAfterNamed(name)), _) => {
            return Err(ParamError::RequiredAfterOptional(name));
        }
        (Err(err), _) => return Err(ParamError::Args(err)),
    };
    params_from_args(args)
}

/// Parameters from a `params:` list, one `name` or `name=default` per entry.
pub fn parse_param_entries<'a>(
    entries: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Param>, ParamError> {
    let mut args = Vec::new();
    for entry in entries {
        let probe = format!("{entry})");
        match parse_arg_list(&probe) {
            (Ok(mut parsed), end) if end == probe.len() && parsed.len() == 1 => {
                args.push(parsed.remove(0));
            }
            _ => return Err(ParamError::Invalid(entry.to_string())),
        }
    }
    params_from_args(args)
}

fn params_from_args(args: Vec<Arg>) -> Result<Vec<Param>, ParamError> {
    let mut params: Vec<Param> = Vec::new();
    for arg in args {
        let param = match arg.name {
            Some(name) => Param {
                name,
                default: Some(arg.value),
            },
            None if is_identifier(&arg.value) => Param {
                name: arg.value,
                default: None,
            },
            None => return Err(ParamError::Invalid(arg.value)),
        };
        if params.iter().any(|p| p.name == param.name) {
            return Err(ParamError::Duplicate(param.name));
        }
        if param.default.is_none() && params.iter().any(|p| p.default.is_some()) {
            return Err(ParamError::RequiredAfterOptional(param.name));
        }
        params.push(param);
    }
    Ok(params)
}

/// Why a call's arguments do not bind. Every case fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    /// Arguments passed to a macro that declares no `params`.
    NoParams,
    /// A named argument that is not a declared parameter.
    Unknown(String),
    /// A parameter given twice.
    Duplicate(String),
    /// More positional arguments than parameters.
    TooMany { max: usize, given: usize },
    /// A required parameter with no argument.
    Missing(String),
    /// `#name (…)`: a space before the parenthesis.
    SpaceBeforeParen,
    /// The argument list does not parse.
    Args(ArgError),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoParams => write!(f, "takes no arguments (it declares no `params`)"),
            Self::Unknown(name) => write!(f, "has no parameter `{name}`"),
            Self::Duplicate(name) => write!(f, "parameter `{name}` is given twice"),
            Self::TooMany { max, given } => write!(
                f,
                "takes at most {max} positional argument(s), {given} given"
            ),
            Self::Missing(name) => write!(f, "is missing required argument `{name}`"),
            Self::SpaceBeforeParen => write!(
                f,
                "has a space before `(`; remove the space to pass arguments"
            ),
            Self::Args(err) => write!(f, "has a malformed argument list: {err}"),
        }
    }
}

/// One parameter's value for one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub name: String,
    pub value: String,
    /// The value came from the declaration's default, not the call.
    pub from_default: bool,
}

/// Bind a call's arguments to `params`, in declaration order.
pub fn bind(params: &[Param], args: &CallArgs) -> Result<Vec<Binding>, BindError> {
    let given: Vec<Arg> = match args {
        CallArgs::Parens(Err(err)) => return Err(BindError::Args(err.clone())),
        CallArgs::Parens(Ok(args)) if params.is_empty() && !args.is_empty() => {
            return Err(BindError::NoParams);
        }
        CallArgs::Parens(Ok(args)) => args.clone(),
        CallArgs::Bare { trailing } => {
            let required: Vec<&Param> = params.iter().filter(|p| p.default.is_none()).collect();
            match trailing {
                Some(word) if word.starts_with_paren && !required.is_empty() => {
                    return Err(BindError::SpaceBeforeParen);
                }
                Some(word) if required.len() == 1 => vec![Arg {
                    name: Some(required[0].name.clone()),
                    value: word.word.clone(),
                }],
                _ => Vec::new(),
            }
        }
    };
    let positional = given.iter().filter(|arg| arg.name.is_none()).count();
    if positional > params.len() {
        return Err(BindError::TooMany {
            max: params.len(),
            given: positional,
        });
    }
    let mut values: Vec<Option<String>> = vec![None; params.len()];
    let mut next_positional = 0usize;
    for arg in given {
        let index = match &arg.name {
            None => {
                next_positional += 1;
                next_positional - 1
            }
            Some(name) => params
                .iter()
                .position(|p| &p.name == name)
                .ok_or_else(|| BindError::Unknown(name.clone()))?,
        };
        if values[index].is_some() {
            return Err(BindError::Duplicate(params[index].name.clone()));
        }
        values[index] = Some(arg.value);
    }
    params
        .iter()
        .zip(values)
        .map(|(param, value)| match (value, &param.default) {
            (Some(value), _) => Ok(Binding {
                name: param.name.clone(),
                value,
                from_default: false,
            }),
            (None, Some(default)) => Ok(Binding {
                name: param.name.clone(),
                value: default.clone(),
                from_default: true,
            }),
            (None, None) => Err(BindError::Missing(param.name.clone())),
        })
        .collect()
}

/// A piece of a parsed body or argument value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    /// `{{name}}`: one call's value for a declared parameter.
    Param(String),
}

/// Append `text` to `pieces`, merging adjacent text.
pub fn push_text(pieces: &mut Vec<Piece>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(Piece::Text(last)) = pieces.last_mut() {
        last.push_str(text);
    } else {
        pieces.push(Piece::Text(text.to_string()));
    }
}

/// Append `more` to `pieces`, merging adjacent text.
pub fn extend_pieces(pieces: &mut Vec<Piece>, more: impl IntoIterator<Item = Piece>) {
    for piece in more {
        match piece {
            Piece::Text(text) => push_text(pieces, &text),
            param => pieces.push(param),
        }
    }
}

/// The `{{param}}` placeholder at the start of `text`, if `text` starts with
/// `{{` but not `{{#`: `Ok((name, len))`, or `Err` with the raw placeholder
/// when it is not `{{identifier}}`.
pub fn placeholder_at(text: &str) -> Option<Result<(&str, usize), String>> {
    let inner = text.strip_prefix("{{")?;
    if inner.starts_with('#') {
        return None;
    }
    let Some(close) = inner.find("}}") else {
        let line = inner.lines().next().unwrap_or_default();
        return Some(Err(format!("{{{{{line}")));
    };
    let name = inner[..close].trim();
    if is_identifier(name) {
        Some(Ok((name, 2 + close + 2)))
    } else {
        Some(Err(format!("{{{{{}}}}}", &inner[..close])))
    }
}

/// Parse `{{param}}` placeholders in `text` against `params`. `\{{` writes
/// literal braces. An undeclared or malformed placeholder is an error.
pub fn parse_template(text: &str, params: &[Param]) -> Result<Vec<Piece>, String> {
    let mut pieces = Vec::new();
    let mut cursor = 0usize;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if rest.starts_with("\\{{") {
            push_text(&mut pieces, "{{");
            cursor += 3;
            continue;
        }
        if let Some(found) = placeholder_at(rest) {
            let (name, len) = found.map_err(|raw| format!("malformed placeholder `{raw}`"))?;
            if !params.iter().any(|p| p.name == name) {
                return Err(format!("undeclared placeholder `{{{{{name}}}}}`"));
            }
            pieces.push(Piece::Param(name.to_string()));
            cursor += len;
            continue;
        }
        let ch = rest.chars().next().expect("cursor in bounds");
        let mut buf = [0u8; 4];
        push_text(&mut pieces, ch.encode_utf8(&mut buf));
        cursor += ch.len_utf8();
    }
    Ok(pieces)
}

/// `pieces` with every parameter replaced by its pieces in `values`.
pub fn substitute(pieces: &[Piece], values: &[(String, Vec<Piece>)]) -> Vec<Piece> {
    let mut out = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) => push_text(&mut out, text),
            Piece::Param(name) => match values.iter().find(|(param, _)| param == name) {
                Some((_, value)) => extend_pieces(&mut out, value.iter().cloned()),
                None => out.push(piece.clone()),
            },
        }
    }
    out
}

/// Display form of `pieces`: parameters as `{{name}}`. With `escape_braces`
/// (a macro that declares `params`), literal `{{` is written `\{{` so the
/// text parses back to the same pieces.
pub fn render_pieces(pieces: &[Piece], escape_braces: bool) -> String {
    let mut out = String::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) if escape_braces => out.push_str(&text.replace("{{", "\\{{")),
            Piece::Text(text) => out.push_str(text),
            Piece::Param(name) => {
                out.push_str("{{");
                out.push_str(name);
                out.push_str("}}");
            }
        }
    }
    out
}

/// Fill every parameter of `pieces` with its inert value. Values are never
/// rescanned for macros or placeholders.
pub fn instantiate(pieces: &[Piece], bindings: &[Binding]) -> String {
    let mut out = String::new();
    for piece in pieces {
        match piece {
            Piece::Text(text) => out.push_str(text),
            Piece::Param(name) => {
                if let Some(binding) = bindings.iter().find(|b| &b.name == name) {
                    out.push_str(&binding.value);
                }
            }
        }
    }
    out
}

#[cfg(test)]
#[path = "macro_call_tests.rs"]
mod tests;
