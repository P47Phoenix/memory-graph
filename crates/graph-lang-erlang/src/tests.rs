use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.erl");

fn run(src: &str) -> Extraction {
    let out = ErlangExtractor.extract(src);
    check(src, &out);
    out
}

fn syms(src: &str) -> Vec<S> {
    let out = run(src);
    assert!(!out.has_errors, "{src}");
    out.symbols
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.kind,
                s.lang_kind.clone().unwrap_or_default(),
                src[s.span.start as usize..s.span.end as usize].to_string(),
            )
        })
        .collect()
}

fn names(s: &[S]) -> Vec<&str> {
    s.iter().map(|x| x.0.as_str()).collect()
}

fn find<'a>(s: &'a [S], name: &str) -> &'a S {
    s.iter()
        .find(|x| x.0 == name)
        .unwrap_or_else(|| panic!("{name} not in {:?}", names(s)))
}

fn triples(s: &[S]) -> Vec<(&str, SymbolKind, &str)> {
    s.iter()
        .map(|x| (x.0.as_str(), x.1, x.2.as_str()))
        .collect()
}

fn errors(src: &str) -> bool {
    run(src).has_errors
}

/// Line and column (1-based, Unicode scalars, BOM not counted) of every
/// byte offset of `src`.
fn line_cols(src: &str) -> Vec<(u32, u32)> {
    let mut v = Vec::with_capacity(src.len() + 1);
    let (mut line, mut col) = (1, 1);
    for c in src.chars() {
        for _ in 0..c.len_utf8() {
            v.push((line, col));
        }
        if c == '\n' {
            line += 1;
            col = 1;
        } else if c != '\u{feff}' {
            col += 1;
        }
    }
    v.push((line, col));
    v
}

/// Symbol spans checked to nest or be disjoint; each symbol's depth.
fn nesting(spans: &[Span]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..spans.len()).collect();
    order.sort_by_key(|&i| (spans[i].start, std::cmp::Reverse(spans[i].end)));
    let mut open: Vec<u32> = Vec::new();
    let mut depth = vec![0; spans.len()];
    for i in order {
        let sp = &spans[i];
        while open.last().is_some_and(|&end| end <= sp.start) {
            open.pop();
        }
        if let Some(&end) = open.last() {
            assert!(
                sp.end <= end,
                "{sp:?} partially overlaps a symbol ending at {end}"
            );
        }
        open.push(sp.end);
        depth[i] = open.len();
    }
    depth
}

/// Exact token and symbol spans; tokens in order, disjoint and covering
/// every character but whitespace; the tokens are exactly the lexer's
/// (keywords aside); symbols in order, nested or disjoint, no token
/// crossing a symbol boundary, lang_kinds from the closed set.
fn check(src: &str, ex: &Extraction) {
    let lc = line_cols(src);
    let (plain, error) = lex::tokenize(src);
    assert_eq!(error, ex.has_errors);
    assert_eq!(plain.len(), ex.tokens.len(), "{src:?}");
    for (a, b) in plain.iter().zip(&ex.tokens) {
        assert_eq!((&a.text, a.span), (&b.text, b.span));
        if a.class != b.class {
            assert!(
                a.class == TokenClass::Identifier && b.class == TokenClass::Keyword,
                "{a:?} became {b:?}"
            );
        }
    }
    let mut prev_end = 0;
    for t in &ex.tokens {
        let (a, b) = (t.span.start as usize, t.span.end as usize);
        assert!(a >= prev_end && a < b, "tokens overlap at {a} in {src:?}");
        assert!(
            src[prev_end..a]
                .chars()
                .all(|c| c.is_whitespace() || c == '\u{feff}'),
            "{src:?}"
        );
        prev_end = b;
        assert_eq!(src.get(a..b), Some(t.text.as_str()), "{src:?}");
        assert_eq!(lc[a], (t.span.start_line, t.span.start_col));
        assert_eq!(lc[b], (t.span.end_line, t.span.end_col));
    }
    assert!(src[prev_end..]
        .chars()
        .all(|c| c.is_whitespace() || c == '\u{feff}'));
    if ex.has_errors {
        assert!(ex.symbols.is_empty());
    }
    let spans: Vec<Span> = ex.symbols.iter().map(|s| s.span).collect();
    let depth = nesting(&spans);
    let crosses = |x: u32| {
        let k = ex.tokens.partition_point(|t| t.span.end <= x);
        ex.tokens.get(k).is_some_and(|t| t.span.start < x)
    };
    let mut last_start = 0;
    for (s, d) in ex.symbols.iter().zip(depth) {
        let sp = &s.span;
        let (a, b) = (sp.start as usize, sp.end as usize);
        assert!(a < b && src.get(a..b).is_some(), "{sp:?} in {src:?}");
        assert!(sp.start >= last_start, "symbols out of order in {src:?}");
        last_start = sp.start;
        assert_eq!(lc[a], (sp.start_line, sp.start_col));
        assert_eq!(lc[b], (sp.end_line, sp.end_col));
        assert!(!s.name.is_empty());
        assert_eq!(s.name.trim(), s.name);
        let lk = s.lang_kind.as_deref().unwrap_or_default();
        assert!(LANG_KINDS.contains(&lk), "lang_kind {lk:?} not in the set");
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        assert!(d >= 1, "{s:?} at depth {d}");
        if let Some(o) = &s.owner {
            assert!(!o.is_empty() && o.trim() == o);
        }
    }
}

/// `name/lang_kind` of every symbol, with the kind's first letter for a
/// Method (`m:`) or Function (`f:`), in source order.
fn list(src: &str) -> String {
    syms(src)
        .iter()
        .map(|s| {
            let k = match s.1 {
                SymbolKind::Method => "m:",
                SymbolKind::Function => "f:",
                _ => "",
            };
            format!("{k}{}/{}", s.0, s.2)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The token texts of one class.
fn of_class(src: &str, class: TokenClass) -> Vec<String> {
    run(src)
        .tokens
        .into_iter()
        .filter(|t| t.class == class)
        .map(|t| t.text)
        .collect()
}

fn texts(src: &str) -> Vec<String> {
    run(src).tokens.into_iter().map(|t| t.text).collect()
}

#[test]
fn fixture() {
    let s = syms(SHAPES);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("shapes", Type, "module"),
            ("gen_server", Other, "behaviour"),
            ("my_proto", Other, "behaviour"),
            ("MAX_SIDES", Constant, "define"),
            ("SQUARE", Function, "define"),
            ("OPEN", Function, "define"),
            ("Quoted", Constant, "define"),
            ("dot", Constant, "define"),
            ("point", Type, "record"),
            ("x", Variable, "field"),
            ("y", Variable, "field"),
            ("shape", Type, "record"),
            ("name", Variable, "field"),
            ("kind", Variable, "field"),
            ("draw", Variable, "field"),
            ("pick", Variable, "field"),
            ("call", Variable, "field"),
            ("bin", Variable, "field"),
            ("?MODULE", Type, "record"),
            ("state", Variable, "field"),
            ("shape", Type, "type"),
            ("pair", Type, "type"),
            ("handle", Type, "opaque"),
            ("tail", Type, "type"),
            ("draw", Method, "callback"),
            ("stop", Method, "callback"),
            ("area", Method, "function"),
            ("area", Method, "function"),
            ("helper", Method, "function"),
            ("helper", Method, "function"),
            ("odd name", Method, "function"),
            ("maybe", Method, "function"),
            ("start", Method, "function"),
        ]
    );
    assert_eq!(
        find(&s, "shapes").3,
        SHAPES[SHAPES.find("-module").unwrap()..].trim_end()
    );
    assert_eq!(find(&s, "x").3, "x = 0 :: integer()");
    assert_eq!(find(&s, "name").3, "name :: string() | undefined");
    assert_eq!(find(&s, "kind").3, "'kind'");
    assert_eq!(
        find(&s, "pick").3,
        "pick = case ?MAX_SIDES of 3 -> a, b; _ -> c end"
    );
    assert_eq!(find(&s, "bin").3, "bin = <<\"a,b\", 1:8>>");
    let areas: Vec<_> = s.iter().filter(|x| x.0 == "area").collect();
    assert!(areas[0]
        .3
        .starts_with("-spec area(shape()) -> float().\narea({circle"));
    assert!(areas[0].3.ends_with("_ -> 1.0\n    end."));
    assert!(areas[1].3.starts_with("-spec area(shape(), <<"));
    assert!(areas[1].3.ends_with("+ 1.0."));
    assert_eq!(find(&s, "helper").3, "helper(X) -> [X | lists:seq(1, 3)].");
    assert_eq!(find(&s, "handle").3, "-opaque handle() :: 0..9.");
    let start = &find(&s, "start").3;
    assert!(start.starts_with("start() ->") && start.ends_with(r#""é" "\"."}."#));
}

#[test]
fn lexical_forms() {
    let lit = |s: &str| of_class(s, TokenClass::Literal);
    assert_eq!(
        lit(r#"$a $" $' $% $\\ $\s $\x{41} $\x41b $\101 $\^A $é $$ $\é $"#),
        [
            "$a", "$\"", "$'", "$%", "$\\\\", "$\\s", "$\\x{41}", "$\\x41", "$\\101", "$\\^A",
            "$é", "$$", "$\\é"
        ]
    );
    assert_eq!(lit("[$ , $a]"), ["$ ", "$a"]);
    assert_eq!(texts("$\n$\r\n$\\\n"), ["$", "$", "$\\"]);
    assert_eq!(
        lit("1 1.5 1.5e-3 1.5E+3 1.5e3 16#fF 2#1_01 1_000 0..9 1.e 1.5e 3."),
        [
            "1", "1.5", "1.5e-3", "1.5E+3", "1.5e3", "16#fF", "2#1_01", "1_000", "0", "9", "1",
            "1.5", "3"
        ]
    );
    assert_eq!(texts("1.5e-x 16#"), ["1.5", "e", "-", "x", "16", "#"]);
    assert_eq!(
        lit("\"a\\\"%b\" \"x\ny\" ~\"a\\\"b\" ~b(a\\)b) ~S\"a\\\" ~B[\\] ~s'x' ~/a/ ~<a> ~{a} ~#a# ~|a|"),
        [
            "\"a\\\"%b\"", "\"x\ny\"", "~\"a\\\"b\"", "~b(a\\)b)", "~S\"a\\\"", "~B[\\]",
            "~s'x'", "~/a/", "~<a>", "~{a}", "~#a#", "~|a|"
        ]
    );
    assert_eq!(texts("~p ~"), ["~", "p", "~"]);
    // Triple-quoted (OTP 27), against two strings in older code.
    assert_eq!(
        lit("\"\"\"\n \"a\" \"\"\n  \"\"\" \"\"\"\"\t\r\n\"\"\"\n\"\"\"\" ~\"\"\"\nx\"\n\"\"\""),
        [
            "\"\"\"\n \"a\" \"\"\n  \"\"\"",
            "\"\"\"\"\t\r\n\"\"\"\n\"\"\"\"",
            "~\"\"\"\nx\"\n\"\"\""
        ]
    );
    assert_eq!(lit("\"\"\"a\"\"\""), ["\"\"", "\"a\"", "\"\""]);
    assert_eq!(lit("\"\"\"\na\""), ["\"\"", "\"\na\""]);
    // A closer of too few quotes, and one that is not the first on its line.
    assert!(errors("\"\"\"\"\n\"\"\"\n"));
    assert_eq!(
        lit("\"\"\"\"\n\"\"\"\"\"\"\n"),
        ["\"\"\"\"\n\"\"\"\"", "\"\""]
    );
    assert_eq!(texts("% a \"b\n%% c"), ["% a \"b", "%% c"]);
    assert_eq!(
        texts("\u{feff}#!/usr/bin/env escript\n%%! -smp"),
        ["#!/usr/bin/env escript", "%%! -smp"]
    );
    assert_eq!(texts(" #!a"), ["#", "!", "a"]);
    // A quoted plain word keeps its bare word.
    assert_eq!(
        texts("'end' 'a b' '' 'a\\'b' 'x\ny'"),
        ["'", "end", "'", "'a b'", "''", "'a\\'b'", "'x\ny'"]
    );
    assert_eq!(
        texts("n@h X@1 _@ a / b // c /* d"),
        ["n@h", "X@1", "_@", "a", "/", "b", "/", "/", "c", "/", "*", "d"]
    );
    assert_eq!(texts("`a"), ["`", "a"]);
    assert_eq!(
        of_class(
            "fun end 'end' ?if #if{} maybe else Xend end1",
            TokenClass::Keyword
        ),
        ["fun", "end"]
    );
}

/// Three quotes with text after them on the line are a string and `""`.
#[test]
fn quotes_of_old_code() {
    assert_eq!(
        texts("\"\"\"a\" b\n\"\"\"\"\n"),
        ["\"\"", "\"a\"", "b", "\"\"", "\"\""]
    );
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "f() -> \"a.",
        "f() -> 'a.",
        "f() -> ~b[a.",
        "f() -> ~\"\"\"a",
        "f() -> $a, \"\\\"",
    ] {
        assert!(
            errors(&format!("-record(r, {{a}}).\n{src}\ng() -> ok.\n")),
            "{src}"
        );
    }
    for src in ["f( -> a.", "f() -> ).", "f() -> case.", "~p", "$"] {
        assert!(!errors(src), "{src}");
        assert_eq!(
            list(&format!("{src}\n.\ng() -> ok."))
                .split(' ')
                .next_back(),
            Some("f:g/function"),
            "{src}"
        );
    }
}

/// Where a form ends, and that a broken one costs no other.
#[test]
fn full_stops() {
    assert_eq!(list("f() -> 1.0.g() -> 2."), "f:f/function");
    assert_eq!(list("f() -> a.%c\ng() -> b."), "f:f/function f:g/function");
    assert_eq!(
        list("f() -> R#r.a, [1, ...], 0..9, $..\ng() -> b"),
        "f:f/function f:g/function"
    );
    assert_eq!(list("f() -> a....\ng() -> b."), "f:f/function f:g/function");
    assert_eq!(list("f() -> 0.. g() -> b."), "f:f/function");
    assert_eq!(syms("f() -> a. g() -> b.")[1].3, "g() -> b.");
    assert_eq!(
        list("-define(A, case x of (.\n-define(B, }) ).\nf([}]) -> ok.\n"),
        "A/define B/define f:f/function"
    );
    assert_eq!(
        list("f(X) ->\n  case X of\ng() -> ok.\nh() -> ok."),
        "f:f/function f:h/function"
    );
}

#[test]
fn functions() {
    assert_eq!(
        list("f(X) when X > 1 -> a;\nf(_) -> b.\nf(X, Y) -> c."),
        "f:f/function f:f/function"
    );
    assert_eq!(list("-module(m).\nf() -> a."), "m/module m:f/function");
    assert_eq!(
        list("-module(m).\n-module(n).\nf() -> a."),
        "m/module m:f/function"
    );
    assert_eq!(list("-module('a.b').\n-module(c)."), "a.b/module");
    assert_eq!(list("-module(a.b.c).\n"), "a.b.c/module");
    assert_eq!(list("-module(m, [A, B]).\n"), "m/module");
    // Not definitions.
    for src in [
        "foo(X).",
        "Foo(X) -> a.",
        "f -> a.",
        "foo:bar(X) -> a.",
        "?F(X) -> a.",
        "case(X) -> a.",
        "-export([f/1]).",
        "-import(m, [f/1]).",
        "-f(X) -> a.",
        "[f(X) -> a].",
        "f(X) = a.",
        "f(X) - > a.",
        "-else.",
        "-module(M).",
        "-record(R, {a}).",
        "-type T() :: a.",
        "-type a :: b.",
        "-behaviour(B).",
    ] {
        assert_eq!(list(src), "", "{src}");
    }
    // Macros in the header.
    assert_eq!(
        list("?STUB f(X) -> a.\n?S(1, 2)\ng() -> b.\nh(X) ?WHEN(X) -> c.\nf(?A(X), ?B) -> d."),
        "f:f/function f:g/function f:h/function f:f/function"
    );
    // Macros for whole clauses.
    assert_eq!(
        list("?C(a);\n?C(b);\n?D;\nf(_) -> no.\n?C(a); ?C(b).\n?C(a); X.\ng() -> 1."),
        "f:f/function f:g/function"
    );
    // Reserved words quoted, and `maybe` and `else` as names.
    assert_eq!(
        list("'case'(X) -> a.\nmaybe(X) -> X.\nelse() -> b.\n'a b'() -> c."),
        "f:case/function f:maybe/function f:else/function f:a b/function"
    );
}

/// A `-spec` belongs to the function right after it.
#[test]
fn specs() {
    let first = |src: &str| syms(src).last().unwrap().3.starts_with("-spec");
    assert!(first("-spec f(a, b) -> c.\nf(A, B) -> c."));
    assert!(first("-spec f() -> c.\n%% doc\nf() -> c."));
    assert!(first("-spec(f(a) -> c).\nf(A) -> c."));
    assert!(first("-spec m:f(a) -> c; (b) -> d.\nf(A) -> c."));
    assert!(first(
        "-spec 'f'(a) -> c.\n-doc \"\"\"\n d\n \"\"\".\nf(A) -> c."
    ));
    assert!(first(
        "-spec f(a, <<_:8, _:_*8>>, {b, c}) -> c.\nf(A, <<B, C>>, [D, E]) -> c."
    ));
    assert!(!first("-spec f(a) -> c.\nf(A, B) -> c."));
    assert!(!first("-spec f(a) -> c.\nf() -> c."));
    assert!(!first("-spec f(a) -> c.\ng(A) -> c."));
    assert!(!first("-spec f(a) -> c.\n-ifdef(X).\nf(A) -> c."));
    assert!(!first("-spec f(a) -> c.\ng(A) -> c.\nf(A) -> c."));
    assert!(!first("-doc \"d\".\nf(A) -> c."));
    assert_eq!(list("-spec f(a) -> c.\n-doc \"d\"."), "");
    assert_eq!(
        list("-callback f(a) -> c.\n-callback(g() -> c).\n-callback 'h i'() -> c."),
        "f:f/callback f:g/callback f:h i/callback"
    );
}

#[test]
fn records_types_and_macros() {
    assert_eq!(list("-record(r, {})."), "r/record");
    assert_eq!(
        list("-record(r, {a, b=1, c::t(), 'd e' = 2, ?F, _ = '_', x y, })."),
        "r/record a/field b/field c/field d e/field"
    );
    // Blocks in defaults, and words that open none.
    assert_eq!(list("-record(r, {a = begin x, y end, b = if X -> a, b; true -> c end, c = receive x -> a, b, c end, d = try a, b catch _ -> c end, e})."), "r/record a/field b/field c/field d/field e/field");
    assert_eq!(list("-record(r, {a = fun() -> x, y, z end, b = fun F() when A -> x, y end, c = fun f/1, d = fun m:f/1, e})."), "r/record a/field b/field c/field d/field e/field");
    assert_eq!(list("-record(r, {a :: fun((x, y) -> z), b :: fun(), c = 'begin', d = ?case, e = #{x => 1, y => 2}, f})."), "r/record a/field b/field c/field d/field e/field f/field");
    assert_eq!(
        list("-record(r, {a = <<1, 2>>, b = <<<<X, 1>> || X <- [1, 2]>>, c = x >> y, d})."),
        "r/record a/field b/field c/field d/field"
    );
    assert_eq!(
        list("-record(r, {a = end, b})."),
        "r/record a/field b/field"
    );
    let s = syms("-record(r, {i = fun() -> maybe 1 ?= 1, 2 end, 3 end, j}).");
    assert_eq!(s[1].3, "i = fun() -> maybe 1 ?= 1, 2 end, 3 end");
    assert_eq!(names(&s), ["r", "i", "j"]);
    for body in [
        "X = 1",
        "{a, X} ?= b",
        "[X] ?= b",
        "#{a := X} ?= b",
        "<<X>> ?= b",
        "?M",
        "\"a\" ?= b",
        "'a b' ?= b",
        "'ok' ?= b",
        "-1",
        "+1",
        "(X) ?= b",
        "$a",
        "~\"a\"",
        "not X",
        "fun f/1",
        "#a{} ?= b",
        "\"\"\"\n a\n \"\"\"",
        "ok ?= b",
        "begin a, b end",
    ] {
        let field = format!("a = maybe {body}, c else _ -> d end");
        assert_eq!(syms(&format!("-record(r, {{{field}, b}})."))[1].3, field);
    }
    // A record named `maybe`, and other places where it is a name.
    assert_eq!(
        list("-record(r, {a = #maybe{x = 1}, b, c})."),
        "r/record a/field b/field c/field"
    );
    assert_eq!(
        list("-record(r, {a :: #maybe{}, b = X#maybe.y, c = X#maybe{y = 1}, d})."),
        "r/record a/field b/field c/field d/field"
    );
    assert_eq!(list("-record(r, {a = case x of maybe -> b end, b = maybe -- c, c = maybe ++ d, d = 'maybe', e})."), "r/record a/field b/field c/field d/field e/field");
    // A comma in a block, a clause or a guard ends no field.
    for value in [
        "try a, b catch _ -> c end",
        "try a, b of c -> d, e after f, g end",
        "fun(X) when X > 1, X < 2 -> x, y end",
        "fun F() when A -> x, y; F() -> z, z end",
        "case a of b -> c, d end",
        "receive x -> a, b end",
        "if X -> a, b end",
        "begin a, b end",
        "fun() -> x, y end",
    ] {
        let field = format!("a = {value}");
        assert_eq!(syms(&format!("-record(r, {{{field}, b}})."))[1].3, field);
    }
    // `maybe` as a name.
    assert_eq!(list("-record(r, {maybe, b = maybe, c = [maybe], d = maybe(X), e = {maybe}, f :: maybe | x, g = case maybe of maybe -> b end, h = maybe =:= a, i = m:maybe(1), j = maybe orelse b, k = maybe ?= b, l = maybe < b, z})."),
        "r/record maybe/field b/field c/field d/field e/field f/field g/field h/field i/field j/field k/field l/field z/field");
    assert_eq!(
        list("-record(r, {maybe = 1, b})."),
        "r/record maybe/field b/field"
    );
    assert_eq!(
        list("-record(r, {maybe :: a, b})."),
        "r/record maybe/field b/field"
    );
    assert_eq!(
        list("-record(r, {a, b).\nf() -> a."),
        "r/record f:f/function"
    );
    assert_eq!(
        list("-type(t() :: a).\n-type u(A) :: {A}.\n-nominal n() :: a.\n-opaque(o() :: b)."),
        "t/type u/type n/nominal o/opaque"
    );
    assert_eq!(list("-define(a, 1).\n-define(B, ).\n-define(C(), x).\n-define(_D, x).\n-define('E F', x).\n-define(1, x).\n- define(G, x)."), "a/define B/define f:C/define _D/define E F/define G/define");
    let s = syms("-behaviour(b).\nf() -> ok.");
    assert_eq!(
        (s[0].1, s[0].3.as_str()),
        (SymbolKind::Other, "-behaviour(b).")
    );
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}-module(m).\r\n\r\n-record(r, {é :: \"né\",\u{a0}b}).\r\nélan(X)\u{a0}->\r\n  \"é\ré\".\r\ng() -> 名\u{2028}.\r\n";
    let s = syms(src);
    assert_eq!(names(&s), ["m", "r", "é", "b", "élan", "g"]);
    assert_eq!(find(&s, "é").3, "é :: \"né\"");
    assert_eq!(find(&s, "élan").3, "élan(X)\u{a0}->\r\n  \"é\ré\".");
    assert!(find(&s, "m").3.starts_with("-module") && find(&s, "m").3.ends_with("\u{2028}."));
}

/// Brackets nested ever deeper: no recursion.
#[test]
fn deep_nesting_is_bounded() {
    for (open, close) in [
        ("(", ")"),
        ("[", "]"),
        ("<<", ">>"),
        ("begin ", " end"),
        ("fun() -> ", " end"),
    ] {
        for (head, tail) in [("f(", ") -> a"), ("-record(r, {a = ", "})")] {
            let src = format!(
                "{head}{}{}{tail}.\ng() -> 1.",
                open.repeat(100_000),
                close.repeat(100_000)
            );
            let h = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || {
                    ErlangExtractor
                        .extract(&src)
                        .symbols
                        .last()
                        .map(|s| s.name.clone())
                })
                .unwrap();
            assert_eq!(h.join().unwrap().as_deref(), Some("g"), "{open}");
        }
    }
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("", "?M(a);", ""),
    ("", "?M(;", ""),
    ("", "?M ", "f() -> a."),
    ("", "f() -> a.\n", ""),
    ("-module(m).\n", "f() -> a.\n", ""),
    ("", "-module(m).\n", ""),
    ("", "-module(M).\n", ""),
    ("-module(", "a.", ""),
    ("-module(", "a.\n", ""),
    ("", "-spec f(a) -> b.\n", "f(A) -> b."),
    ("-spec f(", "<<", ""),
    ("-spec f(", "a, ", ") -> b.\nf(A) -> c."),
    ("", "-doc \"\".\n", ""),
    ("", "?A ", "f() -> a."),
    ("", "?A(", ""),
    ("", "f(", ""),
    ("", "f(X) -> a; ", "."),
    ("", "(", ""),
    ("", ")", ""),
    ("", "(", ")"),
    ("", "[(", ""),
    ("", "{(}", ""),
    ("", "<<", ""),
    ("", "-record(r, {", ""),
    ("-record(r, {", "a, ", "})."),
    ("-record(r, {", "a = fun() -> ", "})."),
    ("-record(r, {", "a = fun(", "})."),
    ("-record(r, {", "fun ", "})."),
    ("-record(r, {", "begin a, ", "})."),
    ("-record(r, {", ",", "})."),
    ("", "\"", ""),
    ("", "\"\"", ""),
    ("", "\"\"\"\n", ""),
    ("", "\"\"\" ", ""),
    ("", "\"\"\"a", ""),
    ("", "\"\"\"\"\"\"\n\"\"\"\n", ""),
    ("", "\"\"\"\"\n\"\"\"\n", ""),
    ("\"\"\"\"\"\n", "\"\"\"\n", ""),
    ("", "~", ""),
    ("", "~a", ""),
    ("", "~a(", ""),
    ("", "~\"\"\"", ""),
    ("", "'", ""),
    ("", "'a'", ""),
    ("", "'a ", ""),
    ("", "\\'", ""),
    ("'", "\\", ""),
    ("", "$", ""),
    ("", "$\\", ""),
    ("", "$\\x{", ""),
    ("", ".", ""),
    ("", ". ", ""),
    ("", "a.", ""),
    ("", "a@", ""),
    ("", "@", ""),
    ("", "a", ""),
    ("", "é", ""),
    ("", "\u{a0}", ""),
    ("", "1.", ""),
    ("", "1_", ""),
    ("", "1#", ""),
    ("", "1.5e+", ""),
    ("", "%", ""),
    ("", "%\n", ""),
    ("", "-", ""),
    ("", "- ", ""),
    ("", "->", ""),
    ("", "::", ""),
    ("", "`", ""),
    ("", "end ", ""),
    ("", "\n", ""),
    ("", " ", ""),
];

/// Pieces that open, continue or close a form, for [`pairs_timing`].
const PIECES: &[&str] = &[
    "\"",
    "\"\"\"",
    "\"\"\"\"",
    "\\\"",
    "~",
    "~b",
    "~S(",
    "'",
    "'a'",
    "\\",
    "$",
    "$\\",
    "%",
    "\n",
    "\r\n",
    " ",
    ".",
    ". ",
    "..",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    "<<",
    ">>",
    ", ",
    "; ",
    " -> ",
    " :: ",
    " = ",
    "a",
    "a ",
    "a@",
    "é",
    "1",
    "1.",
    "16#",
    "#r",
    "?M",
    "?M(",
    "f(",
    "f(X)",
    "f(X) -> a",
    "f(X) when ",
    "fun ",
    "fun(",
    "fun(X) -> ",
    "begin ",
    "case ",
    "maybe ",
    "end ",
    "-module(m)",
    "-module(a",
    "-record(r, {",
    "-define(M, ",
    "-type t(",
    "-spec f(X) -> a",
    "-spec f(",
    "-callback f(",
    "-doc a",
    "-behaviour(b)",
    "-ifdef(X)",
    "|",
];

/// What a run of pieces may stand in.
const HEADS: &[&str] = &[
    "",
    "-module(m).\n",
    "-record(r, {a = ",
    "-spec f(",
    "f(",
    "?M(",
    "f(X) -> ",
    "\"\"\"\"\"\n",
];

const HEADS_OF_RUNS: (&str, &str) = ("-record(r, {a = b", "}).\nf(X) -> b.");

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        ErlangExtractor.extract(&src);
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("extraction took over 20 s: {label:?}"))
}

fn run_of(bytes: usize, (before, unit, after): (&str, &str, &str)) -> String {
    format!("{before}{}{after}", unit.repeat(bytes / unit.len() + 1))
}

/// Pathological shapes stay linear: 1 MB each, well under 10 s in a debug
/// build on a busy machine (a quadratic scan takes minutes). Four at a time.
#[test]
fn pathological_inputs_are_linear() {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(&r) = RUNS.get(at) else { break };
                let took = bounded(run_of(1_048_576, r));
                assert!(took < std::time::Duration::from_secs(10), "{r:?}: {took:?}");
            });
        }
    });
}

/// Prints the time each run takes at 1, 2, 4 and 8 MB (run with
/// `--release -- --ignored --nocapture runs_timing`): each doubling should
/// take about twice as long.
#[test]
#[ignore]
fn runs_timing() {
    for &r in RUNS {
        let t: Vec<f64> = [1usize, 2, 4, 8]
            .iter()
            .map(|mb| {
                let src = run_of(mb * 1_048_576, r);
                (0..3)
                    .map(|_| bounded(src.clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.2} x{:.2} x{:.2}  {r:?}",
            t[0],
            t[1],
            t[2],
            t[3],
            t[1] / t[0].max(0.01),
            t[2] / t[1].max(0.01),
            t[3] / t[2].max(0.01),
        );
    }
}

/// Prints every pair of pieces whose alternation grows faster than linearly (run with `--release -- --ignored --nocapture
/// pairs_timing`): 2 MB must take less than three times 1 MB.
#[test]
#[ignore]
fn pairs_timing() {
    let mut slow = 0;
    for a in PIECES {
        for b in PIECES {
            for (before, unit, after) in [
                (String::new(), format!("{a}{b}"), String::new()),
                (a.repeat(100_000), b.to_string(), String::new()),
            ] {
                let time = |mb: usize| {
                    let src = run_of(mb * 1_048_576, (&before, &unit, &after));
                    bounded(src).as_secs_f64() * 1000.0
                };
                let one = time(1);
                if one < 150.0 {
                    continue;
                }
                let (one, two) = (time(1).min(one), time(2).min(time(2)));
                if two > 3.0 * one || one > 1000.0 {
                    slow += 1;
                    println!("{one:.0} -> {two:.0} ms  {a:?} {b:?} {}", before.len());
                }
            }
        }
    }
    println!("pairs: {}, slow: {slow}", 2 * PIECES.len() * PIECES.len());
}

/// Prints every shape of up to four parts that is slower than linear (run
/// with `--release -- --ignored --nocapture shapes_timing`): in each context
/// of `HEADS`, `A...A B`, `AB...AB` and, at the top level, `ABC...ABC`, each
/// piece as it is and on a line of its own. What a scan looks for in vain
/// may need a context to start it and a last part to fail it. 32 KB take 2
/// to 5 ms; a slow shape is one that takes over 25 ms, and over 6 times that
/// for 4 times the size.
#[test]
#[ignore]
fn shapes_timing() {
    type Extract = fn(&str) -> Extraction;
    let scanners: &[Extract] = &[|s| ErlangExtractor.extract(s)];
    let lines: Vec<String> = PIECES
        .iter()
        .flat_map(|p| [p.to_string(), format!("{p}\n"), format!("  {p}\n")])
        .collect();
    let time = |scan: Extract, (head, unit, tail): (&str, &str, &str), kb: usize| {
        let src = run_of(kb * 1024, (head, unit, tail));
        let t = std::time::Instant::now();
        scan(&src);
        t.elapsed().as_secs_f64() * 1000.0
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let count = std::sync::atomic::AtomicUsize::new(0);
    let slow = std::sync::atomic::AtomicUsize::new(0);
    let relaxed = std::sync::atomic::Ordering::Relaxed;
    let shape = |parts: (&str, &str, &str)| {
        for &scan in scanners {
            count.fetch_add(1, relaxed);
            let least = |kb: usize| {
                (0..4)
                    .map(|_| time(scan, parts, kb))
                    .fold(f64::MAX, f64::min)
            };
            if time(scan, parts, 32) > 25.0 && least(32) > 25.0 && least(128) > 6.0 * least(32) {
                slow.fetch_add(1, relaxed);
                println!("{:.0} -> {:.0} ms  {parts:?}", least(32), least(128));
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| loop {
                let at = next.fetch_add(1, relaxed);
                let Some(a) = lines.get(at) else { break };
                for b in &lines {
                    for head in HEADS {
                        shape((head, a, b));
                        shape((head, &format!("{a}{b}"), ""));
                    }
                }
                let Some(a) = PIECES.get(at) else { continue };
                for b in PIECES {
                    for c in PIECES {
                        shape(("", &format!("{a}{b}{c}"), ""));
                    }
                }
            });
        }
    });
    println!("shapes: {count:?}, slow: {slow:?}");
}

/// No function calls itself once per token: long runs of each piece, alone
/// and in a declaration, on a small stack.
#[test]
fn runs_need_no_stack() {
    for p in PIECES {
        for (head, tail) in [("", ""), HEADS_OF_RUNS] {
            let src = format!("{head}{}{tail}", p.repeat(10_000));
            let h = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || ErlangExtractor.extract(&src).tokens.len())
                .unwrap();
            assert!(h.join().is_ok(), "{p:?}");
        }
    }
}

#[test]
fn metadata() {
    assert_eq!(ErlangExtractor.language(), "erlang");
    assert_eq!(ErlangExtractor.extensions(), ["erl", "hrl", "escript"]);
    assert!(ErlangExtractor.version().starts_with("erlang-scan-1+tok"));
}

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &ErlangExtractor.extract(src));
    }
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

/// `at` moved back to a character boundary of the fixture.
fn boundary(at: usize) -> usize {
    let mut at = at.min(SHAPES.len());
    while !SHAPES.is_char_boundary(at) {
        at -= 1;
    }
    at
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!~|&%?^.,:\\\\\\-_ \t\n\r\u{e9}\u{540d}\u{a9}\u{1f680}\u{feff}\u{a0}\u{3000}\u{2028}\u{85}\u{201c}\u{201d}\u{2018}\u{2019}]{0,200}") {
        check(&src, &ErlangExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(-module\\(m\\)\\.\n|-behaviour\\(b\\)\\.|-record\\(r, \\{|-record\\(|-define\\(M, |-define\\(M\\(X\\), |-type t\\(\\) :: |-opaque |-nominal |-callback c\\(|-callback c\\(\\) -> |-spec f\\(X\\) -> |-spec f\\(\\) -> |-doc \"d\"\\.|-ifdef\\(T\\)\\.\n|-else\\.\n|-endif\\.\n|-export\\(\\[f/1\\]\\)\\.|f\\(X\\) -> |f\\(\\) when |f\\(|'q r'\\(X\\) -> |'f'\\(\\) -> |\\?M|\\?M\\(X\\) |fun\\(X\\) -> |fun f/1|fun m:f/1|fun N\\(|case |of |if |begin |receive |try |maybe |maybe\\(|catch |after |end|end|end|#r\\{|R#r\\.a|<<|>>|<<\"a\">>|a = 1|b :: t\\(\\)|, |; |-> |:: |:= |=> |=|\\| |\\|\\| |\\$a|\\$\"|\\$'|\\$ |\\$\\\\n|\\$\\\\x\\{41\\}|\\$|'|\"|\"s\\\\\"\"|\"\"\"\n|\n\"\"\"|\"\"\"|\"\"\"\"|~b\"|~S\\(|~|\\.\\.|\\.\\.\\.|1\\.5e-3|16#ff|0\\.\\.9|n@h|% c\"|%|#!|`|\\{|\\{|\\}|\\}|\\[|\\]|\\(|\\)|\\)|\\.|\\.\n|\\.\n|\\.\n|\\. |é|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n| | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &ErlangExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..6000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &ErlangExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..6000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &ErlangExtractor.extract(&src));
        check(&SHAPES[..a], &ErlangExtractor.extract(&SHAPES[..a]));
    }
}
