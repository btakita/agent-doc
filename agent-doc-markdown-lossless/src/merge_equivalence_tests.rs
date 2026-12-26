//! `#q-880291a73792`: the span-splitting merge against the tree-backed merge
//! it replaced ([`frozen_tree_merge`]), plus the build-count pins.
//!
//! Set `AGENT_DOC_LOSSLESS_MERGE_SEEDS` to run more seeds than the default.

// The module is already test-only. Repeating the attribute here tells source scans
// that read one file at a time that the markers below are never written.
#[cfg(test)]
use super::*;

/// xorshift64*: deterministic, so a failing seed reproduces.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

const NAMES: &[&str] = &[
    "exchange",
    "queue",
    "run",
    "backlog",
    "status",
    "log",
    "frontmatter",
    "x-1",
];

/// Whole lines: ordinary text, multi-byte text, list rows, and marker lookalikes.
const LINES: &[&str] = &[
    "plain words\n",
    "\n",
    "   \n",
    "\t\n",
    "- do [#a1] a thing\n",
    "- [ ] [#b2] repeated row\n",
    "- [ ] [#b2] repeated row\n",
    "  - nested child\n",
    "    indented code <!-- agent:log -->\n",
    "### Re: topic — modèle\n",
    "❯ 世界 📥 e\u{301}\u{200d}🧑‍🚀 ünï\n",
    "\u{feff}bom and nul \0 text\n",
    "\u{a0}\u{2003}\n",
    "---\n",
    "title: not a header\n",
    "<!-- a plain comment -->\n",
    "<!-- agent:boundary:abc123 -->\n",
    "inline <!-- agent:status --> marker\n",
    "`<!-- /agent:status -->` in code\n",
    "<!-- unterminated comment\n",
    "--> stray terminator\n",
    "<!--\n",
    "lone cr \r inside\n",
];

const MALFORMED: &[&str] = &[
    "<!-- agent:status -->\n",
    "<!-- /agent:status -->\n",
    "<!-- /agent:log -->\n",
    "<!-- agent: -->\n",
    "<!-- agent:queue\n",
    "<!-- /agent:queue\n",
    "<!--agent:log-->\n",
    "  <!-- agent:run -->\n",
    "stray<!-- /agent:run -->\n",
    "<!-- agent:log --> trailing\n",
    "<!-- agent:log --><!-- /agent:log -->\n",
    "<!-- /agent:status --><!-- agent:log -->\n",
];

fn lines(rng: &mut Rng, max: usize) -> String {
    (0..rng.below(max + 1)).map(|_| rng.pick(LINES)).collect()
}

fn marker_in_code_block(rng: &mut Rng) -> String {
    let mark = rng.pick(&["```", "~~~", "````"]);
    let name = rng.pick(NAMES);
    let body = lines(rng, 2);
    // Sometimes the fence never closes.
    let close = if rng.chance(85) { mark } else { "" };
    format!("{mark}md\n<!-- agent:{name} -->\n{body}<!-- /agent:{name} -->\n{close}\n")
}

fn component(rng: &mut Rng, depth: usize) -> String {
    let name = rng.pick(NAMES);
    let attrs = rng.pick(&["", "", " patch=append", " queue max_lines=5"]);
    let mut body = String::new();
    if !rng.chance(20) {
        body.push_str(&lines(rng, 4));
        if rng.chance(20) {
            body.push_str(&marker_in_code_block(rng));
        }
        if depth > 0 && rng.chance(6) {
            body.push_str(&component(rng, depth - 1));
            body.push_str(&lines(rng, 2));
        }
    }
    let indent = if rng.chance(1) { "  " } else { "" };
    let end = if rng.chance(8) { "" } else { "\n" };
    format!("{indent}<!-- agent:{name}{attrs} -->\n{body}<!-- /agent:{name} -->{end}")
}

/// A document as separately editable blocks.
fn blocks(rng: &mut Rng) -> Vec<String> {
    let mut out = Vec::new();
    if rng.chance(50) {
        out.push(format!(
            "{}---\nsession: s{}\n---\n",
            rng.pick(&["", "", "\n", " "]),
            rng.below(3)
        ));
    }
    // Most documents are well formed; otherwise nearly every case would refuse.
    let malformed = rng.chance(15);
    for _ in 0..rng.below(9) {
        out.push(match rng.below(10) {
            0..=5 => component(rng, 2),
            6 | 7 => lines(rng, 3),
            8 => marker_in_code_block(rng),
            _ if malformed => rng.pick(MALFORMED).to_string(),
            _ => "\n".to_string(),
        });
    }
    out
}

/// One side of the merge: usually body edits, sometimes framing edits.
fn edited(rng: &mut Rng, base: &[String]) -> Vec<String> {
    let mut side = base.to_vec();
    for block in side.iter_mut() {
        if !rng.chance(45) {
            continue;
        }
        let Some(open_end) = block.find("-->\n").map(|at| at + 4) else {
            continue;
        };
        let Some(close) = block.rfind("<!-- /agent:") else {
            continue;
        };
        if close < open_end {
            continue;
        }
        let body = match rng.below(4) {
            0 => String::new(),
            1 => lines(rng, 4),
            // A small pool, so both sides sometimes make the same edit.
            2 => format!("{}same edit\n", &block[open_end..close]),
            _ => format!("{}{}", lines(rng, 1), &block[open_end..close]),
        };
        block.replace_range(open_end..close, &body);
    }
    if rng.chance(8) {
        let at = rng.below(side.len() + 1);
        let extra = match rng.below(3) {
            0 => rng.pick(MALFORMED).to_string(),
            1 => component(rng, 1),
            _ => lines(rng, 2),
        };
        side.insert(at, extra);
    }
    if !side.is_empty() && rng.chance(4) {
        side.remove(rng.below(side.len()));
    }
    side
}

/// Cut a document at a random character, as a half-delivered buffer would be.
fn truncated(rng: &mut Rng, doc: String) -> String {
    let mut at = rng.below(doc.len() + 1);
    while !doc.is_char_boundary(at) {
        at -= 1;
    }
    doc[..at].to_string()
}

#[derive(Debug, Default)]
struct Seen {
    cases: usize,
    merged: usize,
    merged_from_both_sides: usize,
    refused_opaque: usize,
    refused_framing: usize,
    refused_conflict: usize,
}

/// The decomposition in owned form, comparable across both implementations.
type Owned = Option<(Vec<(Option<String>, String, String)>, Vec<String>)>;

fn new_decomposition(doc: &str) -> Owned {
    let (structure, bodies) = decompose(doc)?;
    let structure = structure
        .into_iter()
        .map(|slot| match slot {
            Struct::Lit(text) => (None, text.to_string(), String::new()),
            Struct::Comp { name, open, close } => (Some(name), open.to_string(), close.to_string()),
        })
        .collect();
    Some((structure, bodies.into_iter().map(str::to_string).collect()))
}

fn old_decomposition(doc: &str) -> Owned {
    use frozen_tree_merge::Struct as Old;
    let (structure, bodies) = frozen_tree_merge::decompose(doc)?;
    let structure = structure
        .into_iter()
        .map(|slot| match slot {
            Old::Lit(text) => (None, text, String::new()),
            Old::Comp { name, open, close } => (Some(name), open, close),
        })
        .collect();
    Some((structure, bodies))
}

fn assert_same(label: &str, base: &str, ours: &str, theirs: &str, seen: &mut Seen) {
    let mut sides = Vec::new();
    for (side, doc) in [("base", base), ("ours", ours), ("theirs", theirs)] {
        let new = new_decomposition(doc);
        assert_eq!(
            new,
            old_decomposition(doc),
            "{label}: {side} decomposes differently\n{doc:?}"
        );
        sides.push(new);
    }
    let new = merge_via_lossless_tree(base, ours, theirs);
    let old = frozen_tree_merge::merge_via_lossless_tree(base, ours, theirs);
    assert_eq!(
        new, old,
        "{label}: merge differs\nbase={base:?}\nours={ours:?}\ntheirs={theirs:?}"
    );

    seen.cases += 1;
    match (&new, sides.iter().all(Option::is_some)) {
        (Some(merged), _) => {
            seen.merged += 1;
            if merged != ours && merged != theirs {
                seen.merged_from_both_sides += 1;
            }
        }
        (None, false) => seen.refused_opaque += 1,
        (None, true) => {
            let frame = |i: usize| &sides[i].as_ref().unwrap().0;
            if frame(0) == frame(1) && frame(0) == frame(2) {
                seen.refused_conflict += 1;
            } else {
                seen.refused_framing += 1;
            }
        }
    }
}

fn generated_case(seed: u64) -> [String; 3] {
    let mut rng = Rng::new(seed);
    let base = blocks(&mut rng);
    let ours = edited(&mut rng, &base);
    // Rarely, a side that shares no history with the base.
    let theirs = if rng.chance(3) {
        blocks(&mut rng)
    } else {
        edited(&mut rng, &base)
    };
    let mut docs = [base.concat(), ours.concat(), theirs.concat()];
    if rng.chance(20) {
        docs = docs.map(|doc| doc.replace('\n', "\r\n"));
    } else if rng.chance(3) {
        docs[1] = docs[1].replace('\n', "\r\n");
    }
    if rng.chance(5) {
        let side = rng.below(3);
        docs[side] = truncated(&mut rng, std::mem::take(&mut docs[side]));
    }
    docs
}

#[test]
fn generated_documents_merge_and_refuse_exactly_as_the_tree_merge_did() {
    let seeds = match std::env::var("AGENT_DOC_LOSSLESS_MERGE_SEEDS") {
        Ok(value) => value.parse().expect("a seed count"),
        Err(_) => 4_000u64,
    };
    let mut seen = Seen::default();
    for seed in 1..=seeds {
        let [base, ours, theirs] = generated_case(seed);
        assert_same(&format!("seed {seed}"), &base, &ours, &theirs, &mut seen);
    }
    println!("{seen:?}");
    // The comparison proves nothing about an outcome the generator never reaches.
    let floor = seen.cases / 100;
    for (outcome, count) in [
        ("merged", seen.merged),
        ("merged from both sides", seen.merged_from_both_sides),
        ("refused: opaque component", seen.refused_opaque),
        ("refused: framing differs", seen.refused_framing),
        ("refused: conflict", seen.refused_conflict),
    ] {
        assert!(count > floor, "too few cases reached `{outcome}`: {seen:?}");
    }
}

/// The durable projection stores the tree's ops, so [`parse`] must also build the
/// same nodes, ids and leaf kinds it built before it shared the tiling.
#[test]
fn generated_documents_parse_to_the_same_tree_ops() {
    let ops = |tree: LosslessTreeCrdt| {
        serde_json::to_value(tree.diff(&TreeVersionFrontier::default())).expect("ops serialize")
    };
    for seed in 1..=500 {
        for doc in generated_case(seed) {
            let tree = parse(&doc);
            assert_eq!(tree.render(), doc, "seed {seed}");
            assert_eq!(
                ops(tree),
                ops(frozen_tree_merge::parse(&doc)),
                "seed {seed}\n{doc:?}"
            );
        }
    }
}

#[test]
fn named_edge_cases_match_the_tree_merge() {
    let docs = [
        "",
        "\n",
        "---\n",
        "<!-- agent:log --><!-- /agent:log -->",
        "<!-- agent:log -->\n<!-- /agent:log -->",
        "<!-- agent:log -->\r\n<!-- /agent:log -->\r\n",
        "<!-- agent:log -->\nnever closed\n",
        "<!-- /agent:log -->\n",
        "  <!-- agent:log -->\nindented opener\n<!-- /agent:log -->\n",
        "<!-- agent:log -->\nstray<!-- /agent:log -->\n",
        "<!-- agent:frontmatter -->\nnamed like the header\n<!-- /agent:frontmatter -->\n",
        "<!-- agent:frontmatter -->\nnamed like the header, never closed\n",
        "<!-- agent:log -->\na\n<!-- /agent:log -->\n<!-- agent:log -->\nb\n<!-- /agent:log -->\n",
        "<!-- agent:run -->\n<!-- agent:log -->\nnested\n<!-- /agent:log -->\n<!-- /agent:run -->\n",
        "```\n<!-- agent:log -->\nfenced\n<!-- /agent:log -->\n```\n",
        "<!-- agent:log -->\n```\n<!-- /agent:log -->\n```\nafter\n<!-- /agent:log -->\n",
        "<!-- agent:log -->\n世界 ☕ e\u{301}\n<!-- /agent:log -->\n",
    ];
    let mut seen = Seen::default();
    for base in docs {
        for ours in docs {
            for theirs in docs {
                assert_same("edge", base, ours, theirs, &mut seen);
            }
        }
    }
    assert_eq!(seen.cases, docs.len().pow(3));
}

/// A document of about `bytes` bytes with two components and multi-byte text.
fn large_doc(bytes: usize) -> String {
    let mut history = String::new();
    let mut topic = 0usize;
    while history.len() < bytes {
        topic += 1;
        history.push_str(&format!(
            "### Re: topic {topic}\n\nResponse {topic} ❯ résumé 世界.\n- detail {topic}\n\n"
        ));
    }
    format!(
        "---\nsession: s1\n---\n\n<!-- agent:exchange -->\n{history}<!-- /agent:exchange -->\n\n<!-- agent:run -->\n- first row\n<!-- /agent:run -->\n"
    )
}

#[test]
fn large_bodies_match_the_tree_merge() {
    let mut seen = Seen::default();
    for bytes in [64_000, 200_000] {
        let base = large_doc(bytes);
        let row = base.replace("- first row\n", "- first row\n- agent row\n");
        let other_row = base.replace("- first row\n", "- other row\n");
        let prompt = base.replace(
            "<!-- /agent:exchange -->",
            "❯ prompt\n<!-- /agent:exchange -->",
        );
        let header = base.replace("session: s1", "session: s2");
        assert_same("disjoint", &base, &row, &prompt, &mut seen);
        assert_same("conflict", &base, &row, &other_row, &mut seen);
        assert_same("framing", &base, &header, &prompt, &mut seen);
    }
    assert_eq!(
        (
            seen.merged_from_both_sides,
            seen.refused_conflict,
            seen.refused_framing
        ),
        (2, 2, 2),
        "{seen:?}"
    );
}

#[test]
fn a_one_megabyte_merge_builds_no_whole_document_tree() {
    let base = large_doc(1_000_000);
    let ours = base.replace("- first row\n", "- first row\n- agent row\n");
    let theirs = base.replace(
        "<!-- /agent:exchange -->",
        "❯ prompt\n<!-- /agent:exchange -->",
    );
    let conflicting = base.replace("- first row\n", "- other row\n");
    let unclosed = base.replace("<!-- /agent:run -->\n", "");

    let before = whole_document_tree_builds_on_this_thread();
    let merged = merge_via_lossless_tree(&base, &ours, &theirs).expect("disjoint edits merge");
    let conflict = merge_via_lossless_tree(&base, &ours, &conflicting);
    let opaque = merge_via_lossless_tree(&base, &unclosed, &theirs);
    let built = whole_document_tree_builds_on_this_thread() - before;

    assert_eq!(
        built, 0,
        "the merge only reads text; it built {built} whole-document trees"
    );
    assert!(merged.contains("- agent row\n") && merged.contains("❯ prompt\n"));
    assert_eq!((conflict, opaque), (None, None));
}

#[test]
fn every_whole_document_tree_build_is_counted() {
    let doc = "<!-- agent:log -->\nx\n<!-- /agent:log -->\n";
    let before = whole_document_tree_builds_on_this_thread();
    let built = || whole_document_tree_builds_on_this_thread() - before;
    parse(doc);
    assert_eq!(built(), 1);
    let projection = project(doc);
    assert_eq!(built(), 2);
    assert_eq!(restore(&projection), doc);
    assert_eq!(built(), 3);
}
