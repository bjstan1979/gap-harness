//! Expected results were checked against PCRE2 10.x.
use gap_search::{Budget, ErrorKind, Hit, Options, Pattern, variants};

fn pattern(source: &str) -> Pattern {
    Pattern::new(source, Options::default()).unwrap_or_else(|e| panic!("{source}: {e}"))
}

fn lines(pattern: &Pattern, text: &str) -> Vec<usize> {
    let mut found = Vec::new();
    pattern.search(text, &mut Budget::new(50_000_000), |hit| {
        found.push(hit.line);
        true
    });
    found
}

#[test]
fn extended_syntax_matches_like_pcre() {
    for (source, yes, no) in [
        ("foo(?!bar)", "foobaz foobar", "foobar"),
        ("(?<!let )mut x", "&mut x", "let mut x"),
        ("(?<=a+b*)c", "aabbc", "bbc"),
        ("^(?!.*test).*unwrap", "x.unwrap()", "test.unwrap()"),
        ("(?=.*lock)(?=.*unwrap)", "m.lock().unwrap()", "m.lock()"),
        (r"\b(\w+) \1\b", "say the the word", "the then"),
        (r"(?<q>['\x22]).*?\k<q>", "a 'b' c", "a 'b\" c"),
        (r"(?i)(ab)\1", "xaBAb", "abba"),
        (r"(a)|b\g{-1}", "a", "b"),
        ("(?>a+)b", "aab", "aac"),
        ("a++b", "aab", "aaa"),
        ("x{,2}y", "xxy", "xx"),
        ("fn main() {", "fn main {", "fn main("),
        (r"\Qa.b(\E", "a.b(", "axb("),
        (r"[^[]\]", "a]", "[]"),
        (r"(?x) a \  b # comment", "a b", "ab"),
        (r"\bfoo\K(?=bar)", "foobar", "foo bar"),
        (r"(?i:A)b(?!C)", "ab", "aB"),
        (r"(?<!\p{L})é", "é", "né"),
    ] {
        let p = pattern(source);
        assert!(p.is_match(yes), "{source} should match {yes:?}");
        assert!(!p.is_match(no), "{source} should not match {no:?}");
        let text = format!("{no}\n{yes}\n{no}\r\n{yes}\r\n");
        assert_eq!(lines(&p, &text), [1, 3], "{source}");
    }
}

#[test]
fn atomic_groups_do_not_give_text_back() {
    assert!(!pattern("(?>a*)ab").is_match("aab"));
    assert!(pattern("(?:a*)ab").is_match("aab"));
}

#[test]
fn engines_follow_the_pattern() {
    for (source, engine) in [
        ("foo|bar", "automaton"),
        ("impl Foo {", "automaton"),
        ("foo(?!bar)", "linear lookaround"),
        (r"(a)\1", "bounded backtracking"),
        ("a++b", "bounded backtracking"),
        (r"\++", "automaton"),
    ] {
        assert_eq!(pattern(source).engine(), engine, "{source}");
    }
}

#[test]
fn empty_iterations_do_not_loop_or_change_the_result() {
    for source in [r"(a*)*\1b", "(?:a*)*(?=b)", "(?>(a|b*)*)b?", r"(|a)+\1"] {
        pattern(source).find("aaaa");
    }
    assert_eq!(pattern("(?:b??)*(?<=a)").find("ab"), Some(1..1));
    assert!(!pattern(r"(?>(?:a|b*)*)b").is_match("ab"));
}

#[test]
fn hostile_patterns_stop_and_say_so() {
    let text = "a".repeat(60) + "bx";
    let p = pattern(r"^((a|aa)+)+\1b(?!x)");
    let outcome = p.search(&text, &mut Budget::new(3_000_000), |_| true);
    assert!(outcome.undecided == 1 && outcome.incomplete, "{outcome:?}");
    // No backreference, so nesting quantifiers costs nothing.
    for source in ["(?=(a+)+$)a", "(?>(a+)+)+b(?!x)", "(?<!(a|aa)+b)x"] {
        let outcome = pattern(source).search(&text, &mut Budget::new(200_000), |_| true);
        assert_eq!(outcome, Default::default(), "{source}");
    }
    assert!(Pattern::new(&"(".repeat(5000), Options::default()).is_err());
    let huge = Pattern::new("(?=((a{500}){500}){500})", Options::default());
    assert_eq!(huge.err().map(|e| e.kind), Some(ErrorKind::TooLarge));
}

#[test]
fn scanning_a_buffer_equals_matching_each_line() {
    let parts = [
        "a", "b", " ", r"\s", r"\w+", "[^a]", "^", "$", r"\b", "(?=b)", "(?!a)", "(?<=a)",
        "(?<! )", "(a|b)", r"(?>a*)", "b*?", ".", r"\A", r"\z", r"(\w)\1",
    ];
    let mut seed = 99u64;
    let mut random = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as usize % n
    };
    for _ in 0..4000 {
        let mut source = String::new();
        for _ in 0..1 + random(4) {
            let part = parts[random(parts.len())];
            if !part.contains(r"\1") || !source.contains('(') {
                source.push_str(part);
            }
        }
        let text: String = (0..random(30))
            .map(|_| ["a", "b", " ", "\n", "\r\n", "\r", "é"][random(7)])
            .collect();
        let p = pattern(&source);
        let expected: Vec<usize> = text
            .lines()
            .enumerate()
            .filter(|(_, line)| p.is_match(line))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(lines(&p, &text), expected, "{source:?} on {text:?}");
    }
}

#[test]
fn a_named_line_break_matches_across_lines() {
    let text = "fn a(\n    x: u8,\n) {\n}\nfn b() {}\n";
    for (source, hit) in [
        (r"a\(\n\s+x", Hit { line: 0, lines: 2 }),
        (r"(?s)fn a.*?\{", Hit { line: 0, lines: 3 }),
        (r"x[\s\S]*?\}", Hit { line: 1, lines: 3 }),
        (r"(?<=,\n)\) \{", Hit { line: 2, lines: 1 }),
    ] {
        let p = pattern(source);
        assert!(p.is_across_lines(), "{source}");
        for text in [text.to_owned(), text.replace('\n', "\r\n")] {
            let mut hits = Vec::new();
            p.search(&text, &mut Budget::new(1_000_000), |h| {
                hits.push(h);
                true
            });
            assert_eq!(hits, [hit], "{source}");
        }
    }
    // These can match a line break but do not ask for one.
    for source in [r"a\(\s+x", "a[^b]+x"] {
        assert!(lines(&pattern(source), text).is_empty(), "{source}");
    }
}

#[test]
fn explicit_newline_survives_class_and_alternation_folding() {
    for source in [
        r"a[ \n]b",
        r"a(?: |\n)b",
        "a[ \n]b",
        r"a[ \x0a]b",
        r"a[ \n]b(?=!)",
        r"a(?: |\n)b(?=!)",
    ] {
        let p = pattern(source);
        assert!(p.is_across_lines(), "{source:?}");
        for text in ["a\nb!", "a\r\nb!"] {
            let mut hits = Vec::new();
            let outcome = p.search(text, &mut Budget::new(1_000_000), |hit| {
                hits.push(hit);
                true
            });
            assert_eq!(outcome, Default::default(), "{source:?}");
            assert_eq!(hits, [Hit { line: 0, lines: 2 }], "{source:?}");
        }
    }
    for source in [r"a\sb", r"a[^x]b", r"a[^\n]b", r"a\sb(?=!)", r"a[^x]b(?=!)"] {
        let p = pattern(source);
        assert!(!p.is_across_lines(), "{source:?}");
        assert!(lines(&p, "a\nb!").is_empty(), "{source:?}");
    }
}

#[test]
fn explicitly_named_crlf_is_not_normalized_away() {
    assert_eq!(lines(&pattern(r"a[^\r\n]*\nb"), "abc\r\nb"), [0]);
    for source in [r"a\r\nb", "a\r\nb", r"a\x0d\x0ab", r"a\r\nb(?=!)"] {
        let p = pattern(source);
        assert!(p.is_across_lines(), "{source:?}");
        assert_eq!(lines(&p, "a\r\nb!"), [0], "{source:?}");
        assert!(lines(&p, "a\nb!").is_empty(), "{source:?}");
    }
    let p = Pattern::new(
        "a\r\nb",
        Options {
            literal: true,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(p.is_across_lines());
    assert_eq!(lines(&p, "a\r\nb"), [0]);
    assert!(lines(&p, "a\nb").is_empty());
}

#[test]
fn mixed_line_endings_are_matched_per_branch() {
    let text = "a\r\nb!\nc\r\nd!\na\nb!\nc\nd!";
    for source in [
        r"a\r\nb|c\nd",
        r"(?:c\nd|a\r\nb)(?=!)",
        r"a\x0d\x0ab|c\x0ad",
        "a\r\nb|c\nd",
    ] {
        assert_eq!(lines(&pattern(source), text), [0, 2, 6], "{source:?}");
    }
    let p = pattern(r"a\r\nb\nc");
    assert_eq!(lines(&p, "a\r\nb\r\nc"), [0]);
    assert!(lines(&p, "a\nb\r\nc").is_empty());
    assert!(lines(&p, "a\r\r\nb\nc").is_empty());
    assert!(lines(&pattern(r"a\r\nb|c\\nd"), "c\r\nd").is_empty());
}

#[test]
fn errors_tell_typos_from_missing_features() {
    for (source, kind) in [
        ("foo(", ErrorKind::Syntax),
        ("[a", ErrorKind::Syntax),
        ("*a", ErrorKind::Syntax),
        (r"(a)\2", ErrorKind::Syntax),
        ("(a)(?1)", ErrorKind::Unsupported),
        (r"(a)?(?(1)b|c)", ErrorKind::Unsupported),
    ] {
        let error = Pattern::new(source, Options::default()).err();
        assert_eq!(error.map(|e| e.kind), Some(kind), "{source}");
    }
}

#[test]
fn variants_explain_common_misses() {
    let found = |source: &str, literal: bool, text: &str| -> Vec<&'static str> {
        let options = Options {
            literal,
            ..Options::default()
        };
        variants(source, options)
            .into_iter()
            .filter(|v| !lines(&v.pattern, text).is_empty())
            .map(|v| v.label)
            .collect()
    };
    assert_eq!(found(r"foo\|bar", false, "bar"), ["with | as alternation"]);
    assert_eq!(
        found(r"\(foo\|bar\)x", false, "barx"),
        ["with | as alternation"]
    );
    assert_eq!(found("a[0]", false, "a[0]"), ["with literal:true"]);
    assert_eq!(found("a|b", true, "b"), ["with literal:false"]);
    assert_eq!(found("Foo", false, "foo"), ["with case_insensitive:true"]);
    let call = "run(\n    first,\n    second,\n)";
    let spaced = ["with any whitespace, also across lines"];
    assert_eq!(found("run(first, second)", true, call), spaced);
    assert!(found("other", false, call).is_empty());
}
