use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/Shapes.swift");

fn run(src: &str) -> Extraction {
    let out = SwiftExtractor.extract(src);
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
        assert!(d <= MAX_DEPTH + 2, "{s:?} at depth {d}");
        if let Some(o) = &s.owner {
            assert!(!o.is_empty() && o.trim() == o);
        }
    }
}

#[test]
fn fixture() {
    let s = syms(SHAPES);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("Shape", Type, "protocol"),
            ("Unit", Type, "associatedtype"),
            ("area", Variable, "var"),
            ("describe", Method, "func"),
            ("Circle", Type, "struct"),
            ("Unit", Type, "typealias"),
            ("radius", Variable, "let"),
            ("label", Variable, "var"),
            ("area", Variable, "var"),
            ("init", Method, "init"),
            ("init", Method, "init"),
            ("describe", Method, "func"),
            ("==", Method, "func"),
            ("Rect", Type, "class"),
            ("w", Variable, "let"),
            ("diagonal", Variable, "var"),
            ("init", Method, "init"),
            ("deinit", Method, "deinit"),
            ("subscript", Method, "subscript"),
            ("unit", Method, "func"),
            ("Rect", Type, "extension"),
            ("area", Variable, "var"),
            ("describe", Method, "func"),
            ("Color", Type, "enum"),
            ("red", Constant, "case"),
            ("green", Constant, "case"),
            ("blue", Constant, "case"),
            ("mix", Constant, "case"),
            ("hex", Variable, "var"),
            ("Registry", Type, "actor"),
            ("shapes", Variable, "var"),
            ("register", Method, "func"),
            ("platformName", Function, "func"),
            ("platformName", Function, "func"),
            ("<*>", Other, "operator"),
            ("default", Function, "func"),
            ("shared", Variable, "let"),
        ]
    );
    let circle = &find(&s, "Circle").3;
    assert!(
        circle.starts_with("@available(iOS 15, *)\npublic struct Circle") && circle.ends_with('}')
    );
    assert_eq!(find(&s, "label").3, "private(set) var label = \"c\"");
    assert_eq!(find(&s, "radius").3, "public let radius: Double");
    let inits: Vec<&S> = s.iter().filter(|x| x.0 == "init").collect();
    assert!(inits[1].3.starts_with("init?(diameter: Int) {") && inits[1].3.ends_with('}'));
    assert_eq!(
        find(&s, "==").3,
        "static func == (lhs: Circle, rhs: Circle) -> Bool { lhs.radius == rhs.radius }"
    );
    assert_eq!(find(&s, "w").3, "let w: Double, h: Double");
    assert_eq!(
        find(&s, "unit").3,
        "class func unit() -> Rect { Rect(w: 1, h: 1) }"
    );
    let ext = s.iter().find(|x| x.2 == "extension").unwrap();
    assert!(ext.3.starts_with("extension Rect: Shape {") && ext.3.ends_with('}'));
    assert_eq!(find(&s, "red").3, "case red");
    assert_eq!(find(&s, "green").3, "green = \"g\"");
    assert_eq!(find(&s, "blue").3, "case blue");
    assert_eq!(find(&s, "mix").3, "indirect case mix(Color, Color)");
    assert_eq!(s[32].3, "func platformName() -> String { \"iOS\" }");
    assert_eq!(find(&s, "<*>").3, "infix operator <*>: AdditionPrecedence");
    let d = &find(&s, "default").3;
    assert!(d.starts_with("func `default`() -> Int {") && d.ends_with('}'));
}

#[test]
fn tokens_of_strings_comments_and_names() {
    let out = run(SHAPES);
    let class = |text: &str| {
        out.tokens
            .iter()
            .filter(|t| t.text == text)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    use TokenClass::*;
    assert_eq!(class("/* nested */"), []);
    assert!(out
        .tokens
        .iter()
        .any(|t| t.class == Comment && t.text == "/// A shape. /* nested */ still a comment { */"));
    assert_eq!(
        class("\"Circle with area \\(String(format: \"%.2f\", area)) and \\(\"nested \\(\"deep\")\")\""),
        [Literal]
    );
    assert_eq!(class("#\"Rect \"\\#(w)x\\#(h)\"\"#"), [Literal]);
    assert_eq!(class("#/[a-z]+\"/#"), [Literal]);
    assert_eq!(class("`default`"), [Identifier]);
    assert!(class("struct").iter().all(|c| *c == Keyword));
    assert!(class("func").iter().all(|c| *c == Keyword));
    // Contextual keywords and member names after `.` stay identifiers.
    assert!(class("actor").iter().all(|c| *c == Identifier));
    let out = run("let a = x.init(); let b = Color.default; let c = .self");
    let kinds: Vec<(&str, TokenClass)> = out
        .tokens
        .iter()
        .filter(|t| matches!(t.text.as_str(), "init" | "default" | "self" | "let"))
        .map(|t| (t.text.as_str(), t.class))
        .collect();
    assert_eq!(
        kinds,
        [
            ("let", Keyword),
            ("init", Identifier),
            ("let", Keyword),
            ("default", Identifier),
            ("let", Keyword),
            ("self", Identifier)
        ]
    );
}

/// The shared tokenizer splits these forms (which is why the crate lexes
/// them itself): interpolations holding quotes and parentheses, raw
/// strings, nested comments.
#[test]
fn shared_tokenizer_would_split_interpolations_and_nested_comments() {
    use graph_core::tokenizer::tokenize_with;
    for src in [
        "\"\\(f(\")\"))\"",
        "#\"a\"b\"#",
        "/* a /* b */ { */",
        "\"\"\"\n\\(\"\"\" ) \"\"\")\n\"\"\"",
    ] {
        let shared = tokenize_with(src, TokenizerOptions::DEFAULT);
        assert!(shared.len() > 1, "{src}");
        let (ours, error) = lex::tokenize(src);
        assert_eq!(ours.len(), 1, "{src}: {ours:?}");
        assert!(!error);
    }
}

#[test]
fn strings_and_regexes() {
    // Parentheses and quotes inside interpolations do not end the string.
    let src = "let a = \"x \\(m[\")\"]) y\"\nlet b = \"\\(\"\\(\"(\")\")\"\nlet c = \"\"\"\n  \\(\"\"\")\"\"\")\n  \"\"\"\nfunc f() {}";
    assert_eq!(names(&syms(src)), ["a", "b", "c", "f"]);
    // Extended delimiters: `"` and `\(` are text, `\#(` interpolates.
    let s = syms("let a = #\"a\"b\\(x)\"#\nlet b = ##\"\"\"\n\"\"\"#\n\"\"\"##\nlet c = #\"\\#(f(\")\"))\"#\nlet d = 1");
    assert_eq!(names(&s), ["a", "b", "c", "d"]);
    assert_eq!(find(&s, "a").3, "let a = #\"a\"b\\(x)\"#");
    // Escapes; an escaped quote; a line continuation in a multi-line string.
    let s = syms("let a = \"q\\\"(\\\\\"\nlet b = \"\"\"\nx \\\ny\n\"\"\"\nlet c = 1");
    assert_eq!(names(&s), ["a", "b", "c"]);
    // Extended regex literals, single- and multi-line; `#` alone is code.
    let s = syms("let r = #/(\\d+)\"/#\nlet m = #/\n  a { b\n/#\nlet n = #selector(f)\n#warning(\"x\")\nlet z = 1");
    assert_eq!(names(&s), ["r", "m", "n", "z"]);
    // Parentheses nest inside an interpolation.
    let (t, error) = lex::tokenize("\"\\(f(a) + \"b\")\"");
    assert!(!error);
    assert_eq!(t.len(), 1, "{t:?}");
    // A one-line `#/` regex without its closer on the line is code.
    let (t, _) = lex::tokenize("let a = 1 #/ 2\nlet b = c /# d");
    assert!(
        t.iter().all(|t| t.span.start_line == t.span.end_line),
        "{t:?}"
    );
    // An interpolation may span lines.
    let s = syms("let a = \"\\(list.map {\n  $0.name\n})\"\nlet b = 2");
    assert_eq!(names(&s), ["a", "b"]);
    // Comments inside interpolations.
    let s = syms("let a = \"\\(x /* \" ( */ )\"\nlet b = \"\\( x // \"\n)\"\nlet c = 1");
    assert_eq!(names(&s), ["a", "b", "c"]);
}

#[test]
fn type_forms() {
    use SymbolKind::*;
    let s = syms("public final class A<T: Equatable>: B, C where T: D { open func f() {} }\nstruct S {}\nenum E: Int {}\nprotocol P: AnyObject, class {}\nactor Q {}\ndistributed actor R {}\nextension Array where Element: Equatable { func g() {} }\nextension Outer.Inner: P {}\nprivate typealias Handler = (Int) -> Void\n@MainActor @objc(Named) class N {}");
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("f", Method, "func"),
            ("S", Type, "struct"),
            ("E", Type, "enum"),
            ("P", Type, "protocol"),
            ("Q", Type, "actor"),
            ("R", Type, "actor"),
            ("Array", Type, "extension"),
            ("g", Method, "func"),
            ("Outer.Inner", Type, "extension"),
            ("Handler", Type, "typealias"),
            ("N", Type, "class"),
        ]
    );
    // Nested types; `class` as a modifier.
    let s = syms("struct A { struct B { enum C { case x } } class var v: Int { 1 }\n class override func f() {} static func g() {} }");
    assert_eq!(names(&s), ["A", "B", "C", "x", "v", "f", "g"]);
    assert_eq!(find(&s, "v").2, "var");
    // Allman braces still open the body; `#if` lines end a declaration.
    let s = syms("class A\n{\n    func f()\n    {\n        let no = 1\n    }\n}\nlet after = 1");
    assert_eq!(names(&s), ["A", "f", "after"]);
    let s = syms("struct A {\n    var a: Int\n    #if DEBUG\n        var b: Int\n    #endif\n    var c: Int\n}");
    assert_eq!(names(&s), ["A", "a", "b", "c"]);
    assert_eq!(find(&s, "b").3, "var b: Int");
    // A directive line ends a declaration whatever its indentation.
    let s = syms("let x = 1\n    #if DEBUG\n    let y = 2\n    #endif\nlet z = 3");
    assert_eq!(names(&s), ["x", "y", "z"]);
    assert_eq!(find(&s, "x").3, "let x = 1");
    // Protocol requirements.
    let s = syms("protocol P {\n    associatedtype T: Hashable = Int\n    var x: Int { get set }\n    static var y: Int { get }\n    init(x: Int)\n    func f() async throws -> T\n    subscript(i: Int) -> T { get }\n    @objc optional func g()\n}");
    assert_eq!(
        names(&s),
        ["P", "T", "x", "y", "init", "f", "subscript", "g"]
    );
}

#[test]
fn functions_and_properties() {
    use SymbolKind::*;
    let s = syms("func a<T>(_ x: T) -> T where T: P { x }\nfunc b() async throws -> Int { 1 }\nprefix func - (v: V) -> V { v }\nfunc ..< (a: A, b: A) -> R { r }\nprivate(set) var c = 1\nlet (d, e) = (1, 2)\nvar f: Int {\n    get { 1 }\n    set { }\n}\nvar g = 0 {\n    didSet { print(g) }\n}\n@MainActor let h = 1\nnonisolated(unsafe) var i = 1\nweak var j: A?\nunowned(safe) let k: A\n@freestanding(expression) public macro m<T>(_ v: T) -> T = #externalMacro(module: \"M\", type: \"M\")");
    assert_eq!(
        triples(&s),
        [
            ("a", Function, "func"),
            ("b", Function, "func"),
            ("-", Function, "func"),
            ("..<", Function, "func"),
            ("c", Variable, "var"),
            ("f", Variable, "var"),
            ("g", Variable, "var"),
            ("h", Variable, "let"),
            ("i", Variable, "var"),
            ("j", Variable, "var"),
            ("k", Variable, "let"),
            ("m", Function, "macro"),
        ]
    );
    assert_eq!(
        find(&s, "f").3,
        "var f: Int {\n    get { 1 }\n    set { }\n}"
    );
    // Local functions and closures are not symbols.
    let s = syms("func f() {\n    func local() {}\n    struct Local {}\n    let x = { (a: Int) in a }\n}\nlet y = { () -> Int in\n    func inner() {}\n    return 1\n}()");
    assert_eq!(names(&s), ["f", "y"]);
    // Expression continuation lines and multi-line parameter lists.
    let s = syms("func f(\n    a: Int,\n    b: Int\n) -> Int {\n    a + b\n}\nlet g = [\n    1,\n]\nlet h = 1");
    assert_eq!(names(&s), ["f", "g", "h"]);
    // Contextual keywords as names; `actor`/`macro` used as identifiers.
    let s = syms("var actor = 1\nlet macro = 2\nfunc open() {}\nactor.run()\nlet z = 1");
    assert_eq!(names(&s), ["actor", "macro", "open", "z"]);
    let s = syms("actor.run()\n    func f() {}\nmacro = 1\n    func g() {}");
    assert_eq!(names(&s), ["f", "g"]);
}

/// Whitespace inside backticks is not part of a name.
#[test]
fn backticked_names_are_trimmed() {
    let s = syms("func ` a`() {}\nfunc `b `() {}\nfunc `\u{a0}c\u{a0}`() {}\nlet `\u{3000}d e\t` = 1\nextension ` E `.` F ` {}");
    assert_eq!(names(&s), ["a", "b", "c", "d e", "E.F"]);
    let mut src = SHAPES.to_string();
    let at = src.find("`default`").unwrap();
    src.insert(at + 1, '\u{a0}');
    find(&syms(&src), "default");
}

#[test]
fn operators_and_top_level_statements() {
    use SymbolKind::*;
    let s = syms("infix operator ∪: AdditionPrecedence\nprefix operator √\npostfix operator ‼\nfunc ∪ (a: S, b: S) -> S { a }\nprefix func √(x: Double) -> Double { x }\ninfix operator <*>");
    assert_eq!(
        triples(&s),
        [
            ("∪", Other, "operator"),
            ("√", Other, "operator"),
            ("‼", Other, "operator"),
            ("∪", Function, "func"),
            ("√", Function, "func"),
            ("<*>", Other, "operator"),
        ]
    );
    assert_eq!(find(&s, "√").3, "prefix operator √");
    // Statements at file level (scripts, main.swift) declare nothing.
    let s = syms("guard let x = y else { fatalError() }\nif let a = b { let c = 1 } else if d { let e = 2 } else { let f = 3 }\nfor i in 0..<3 { let g = i }\nwhile true { break }\nrepeat { let h = 1 } while false\ndo { try f() } catch { let k = 1 }\ndefer { let m = 1 }\nswitch v { case .a: let q = 1\ndefault: break }\nguard let w = v,\n      let u = t\nelse { exit(1) }\nlet z = 1");
    assert_eq!(names(&s), ["z"]);
    // A statement without a block ends at its line; `catch let` binds no
    // symbol.
    assert_eq!(names(&syms("repeat { } while x\nlet z = 1")), ["z"]);
    assert_eq!(
        names(&syms("do { try f() } catch let error as E { }\nlet z = 1")),
        ["z"]
    );
    // `#if` is a directive, not a statement.
    let s = syms("#if os(iOS)\n    func ios() {}\n#endif\nlet z = 1");
    assert_eq!(names(&s), ["ios", "z"]);
    // Inside a type the words are not statements (they cannot be there).
    assert_eq!(
        names(&syms("struct S { var x = 1 }\nif a { }\nlet z = 1")),
        ["S", "x", "z"]
    );
}

/// A type or function header may continue on lines at its own column
/// (`where`, `:`, `->`, `throws`, a `,` continuation): the body is still
/// found. A declaration without a body still ends at its line.
#[test]
fn header_continues_on_the_declaration_column() {
    for (src, want) in [
        ("extension Array\nwhere Element: Equatable\n{ func f() {} }", &["Array", "f"][..]),
        ("struct S<T>\n: P\n{ var x: Int }", &["S", "x"]),
        ("extension TreeDictionary: Encodable\nwhere Key: Encodable, Value: Encodable\n{\n  func encode() {}\n}", &["TreeDictionary", "encode"]),
        ("extension A\nwhere B: C,\nD: E {\n  func f() {}\n}", &["A", "f"]),
        ("struct G<\nT: P\n> {\n  var y: Int\n}", &["G", "y"]),
        ("class H: P &\nQ {\n  func m() {}\n}", &["H", "m"]),
        // `==` in a `where` clause is no assignment: the Allman body opens.
        ("extension Container\nwhere\n  Self: ~Copyable,\n  BorrowingIterator == ContainerIterator<Self>\n{\n  func n() {}\n}", &["Container", "n"]),
        ("public protocol Container<Element>:\n  Iterable, ~Copyable\n  where Element: ~Copyable, Failure == Never\n{\n  associatedtype E\n}", &["Container", "E"]),
    ] {
        let s = syms(src);
        assert_eq!(names(&s), want, "{src}");
        assert!(s[0].3.ends_with('}'), "{src}");
    }
    let s = syms("func g<T>(_ t: T)\nwhere T: P { body() }\nfunc h()\nasync throws\n-> Int {\n  1\n}\ninit(x: Int)\nrethrows {}\nlet z = 1");
    assert_eq!(names(&s), ["g", "h", "init", "z"]);
    assert_eq!(find(&s, "g").3, "func g<T>(_ t: T)\nwhere T: P { body() }");
    assert_eq!(find(&s, "h").3, "func h()\nasync throws\n-> Int {\n  1\n}");
    // A line starting with `,` or `&` continues the header.
    let s = syms("struct S: P\n, Q\n{\n    var x: Int\n}");
    assert_eq!(names(&s), ["S", "x"]);
    assert_eq!((s[0].3.lines().count(), s[0].3.ends_with('}')), (5, true));
    let s = syms("struct S: P\n& Q {\n    var x: Int\n}");
    assert_eq!(names(&s), ["S", "x"]);
    assert_eq!((s[0].3.lines().count(), s[0].3.ends_with('}')), (4, true));
    // Type aliases and associated types continue on header lines too.
    let s = syms("protocol P {\nassociatedtype X\n: Hashable\nassociatedtype Y\n}\ntypealias Bar2<\nT\n> = [T]\nlet z = 1");
    assert_eq!(names(&s), ["P", "X", "Y", "Bar2", "z"]);
    assert_eq!(find(&s, "X").3, "associatedtype X\n: Hashable");
    assert_eq!(find(&s, "Bar2").3, "typealias Bar2<\nT\n> = [T]");
    // Declarations without a body end at their line.
    let s = syms("protocol P {\nfunc a()\nfunc b() async throws -> Int\nvar c: Int { get }\nassociatedtype D\ninit()\n}\nstruct E\nfunc f()\nlet z = 1");
    assert_eq!(names(&s), ["P", "a", "b", "c", "D", "init", "E", "f", "z"]);
    assert_eq!(find(&s, "a").3, "func a()");
    assert_eq!(find(&s, "E").3, "struct E");
}

/// `"""` opens a multi-line string only at the end of its line; an
/// interpolation in a raw string needs its delimiter.
#[test]
fn raw_string_edges() {
    for src in [
        "_ = #\"\"\"\"#\nstruct S {}",
        "_ = #\"\"\"#\nstruct S {}",
        "_ = ##\"\"\" foo # \"# \"##\nstruct S {}",
        "let a = \"x \\(#\"\"\"a\"#)\"\nstruct S {}",
        "let s = #\"a \\( b\"#\nstruct S {}",
        // A backslash without the delimiter escapes nothing in a raw string.
        "let s = #\"a\\\"#\nstruct S {}",
    ] {
        let out = run(src);
        assert!(!out.has_errors, "{src}");
        assert!(out.symbols.iter().any(|s| s.name == "S"), "{src}");
        let lits = out
            .tokens
            .iter()
            .filter(|t| t.class == TokenClass::Literal)
            .count();
        assert_eq!(lits, 1, "{src}: {:?}", out.tokens);
    }
    let s = syms("let s = #\"a \\( b\"#\nstruct S {}");
    assert_eq!(names(&s), ["s", "S"]);
    // CRLF after a multi-line opener.
    let s = syms("let s = \"\"\"\r\n  abc \"quoted\"\r\n  \"\"\"\r\nstruct S {}\r\n");
    assert_eq!(names(&s), ["s", "S"]);
    // A multi-line opener may be followed by blanks.
    let s = syms("let m = \"\"\"  \n  a \"\" b\n  \"\"\"\nstruct S {}");
    assert_eq!(names(&s), ["m", "S"]);
    // `nonisolated` is a modifier: the span starts at it.
    let s = syms("actor A { nonisolated func f() {} }");
    assert_eq!(find(&s, "f").3, "nonisolated func f() {}");
}

#[test]
fn imports_and_dollar_names() {
    // Scoped imports name a declaration kind but declare nothing.
    let s = syms("import Foundation\n@testable import NIOCore\n@_exported import struct WinSDK.socklen_t\nimport let WinSDK.AF_INET; import func WinSDK.bind\nimport class A.B\nfunc f() {}");
    assert_eq!(names(&s), ["f"]);
    // `$` names are one token: projected values, closure shorthand,
    // macro-generated names.
    let s = syms("struct A {\n    func _$willModify() {}\n    var b: some View { Toggle(isOn: $isOn) { $0.x } }\n}");
    assert_eq!(names(&s), ["A", "_$willModify", "b"]);
    let out = run("let a = $isOn; let b = $0 + _$x$y; let c = é$x");
    let ids: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Identifier)
        .map(|t| t.text.as_str())
        .collect();
    // A name mixing `$` with non-ASCII letters is left to the shared
    // tokenizer.
    assert_eq!(ids, ["a", "$isOn", "b", "$0", "_$x$y", "c", "é", "x"]);
}

#[test]
fn enum_cases() {
    let s = syms("enum E {\n    case a, b(Int), c(x: String = \"(\")\n    case d = 1, e\n    @available(*, deprecated) case f\n    indirect case g(E)\n    case h(\n        Int\n    )\n    func m() { switch self { case .a: break; default: break } }\n}");
    assert_eq!(
        names(&s),
        ["E", "a", "b", "c", "d", "e", "f", "g", "h", "m"]
    );
    assert_eq!(find(&s, "a").3, "case a");
    assert_eq!(find(&s, "b").3, "b(Int)");
    assert_eq!(find(&s, "c").3, "c(x: String = \"(\")");
    assert_eq!(find(&s, "f").3, "@available(*, deprecated) case f");
    assert_eq!(find(&s, "h").3, "case h(\n        Int\n    )");
    // `case` at file level (a top-level `switch` or `guard case` in a
    // script) is not one.
    assert_eq!(
        names(&syms(
            "switch x {\ncase .a: break\ndefault: break\n}\nlet z = 1"
        )),
        ["z"]
    );
    assert_eq!(
        names(&syms(
            "guard case let .some(v) = opt else { fatalError() }\nlet z = 1"
        )),
        ["z"]
    );
}

/// Newer and unusual syntax keeps the file's other symbols.
#[test]
fn newer_syntax_keeps_symbols() {
    for (src, want) in [
        // Macros: freestanding expansions, attached macros, #Preview.
        ("#Preview(\"Light\") {\n    ContentView()\n}\nstruct Z {}", &["Z"][..]),
        ("@attached(member, names: named(init))\npublic macro AddInit() = #externalMacro(module: \"M\", type: \"A\")\nstruct Z {}", &["AddInit", "Z"]),
        ("@Observable final class Model { var x = 0 }\nstruct Z {}", &["Model", "x", "Z"]),
        ("#warning(\"todo\")\nstruct Z {}", &["Z"]),
        // Result builders, some/any, parameter packs, typed throws.
        ("struct V: View {\n    var body: some View {\n        VStack { Text(\"\\(x)\") }\n    }\n}\nstruct Z {}", &["V", "body", "Z"]),
        ("func f<each T>(_ v: repeat each T) throws(MyError) -> (repeat each T) {}\nstruct Z {}", &["f", "Z"]),
        // Noncopyable types, consuming and borrowing, sending.
        ("struct F: ~Copyable { consuming func close() {} borrowing func peek() {} }\nstruct Z {}", &["F", "close", "peek", "Z"]),
        ("func g(_ x: sending T) {}\nstruct Z {}", &["g", "Z"]),
        // Package access, isolated deinit, if/switch expressions.
        ("package struct P { package func f() {} isolated deinit {} }\nstruct Z {}", &["P", "f", "deinit", "Z"]),
        ("let x = if a { 1 } else { 2 }\nlet y = switch b { case .c: 1 default: 2 }\nstruct Z {}", &["x", "y", "Z"]),
        // An unknown construct in a body is skipped.
        ("struct A { someFutureKeyword thing { x } var b = 1 }\nstruct Z {}", &["A", "b", "Z"]),
        // `#if` with balanced branches inside a type.
        ("class C {\n#if os(iOS)\n    func ios() {}\n#elseif os(macOS)\n    func mac() {}\n#else\n    func other() {}\n#endif\n}\nstruct Z {}", &["C", "ios", "mac", "other", "Z"]),
        // Swift 6 raw identifiers.
        ("func `test something works`() {}\nstruct Z {}", &["test something works", "Z"]),
    ] {
        assert_eq!(names(&syms(src)), want, "{src}");
    }
    // An `#if` that splits an opening brace (not valid Swift, but seen in
    // the wild) keeps the symbols the scanner can still find.
    let s = syms("#if os(iOS)\nextension A: UIView {\n#else\nextension A: NSView {\n#endif\n    func f() {}\n}\nstruct Z {}");
    assert!(
        names(&s).contains(&"f") && names(&s).contains(&"Z"),
        "{:?}",
        names(&s)
    );
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "let a = \"open\nfunc f() {}",
        "let a = \"\"\"\nopen\nfunc f() {}",
        "/* open /* nested */\nfunc f() {}",
        "let a = \"\\( open\nfunc f() {}",
        "let a = #\"open\"\nfunc f() {}",
        "func `open() {}",
        "let a = \"x\\\nfunc f() {}",
    ] {
        assert!(errors(src), "{src}");
    }
    // Unbalanced brackets are not errors: the scanner resynchronizes.
    for (src, want) in [
        ("func a() {\nfunc b() {}", &["a"][..]),
        ("}}\nfunc a() {}\n)\nlet b = 1", &["a", "b"]),
        ("struct A { func f() { }\nlet x = 1", &["A", "f", "x"]),
    ] {
        assert_eq!(names(&syms(src)), want, "{src}");
    }
    for src in ["", "\u{feff}", "// c", "/* c */", "`a`", "#", "#/", "'a'"] {
        assert!(!errors(src), "{src}");
    }
}

/// Interpolations nested past the cap fail (and set `has_errors`); below
/// it they are one literal.
#[test]
fn interpolation_depth_cap() {
    let nest = |n: usize| {
        format!(
            "let a = {}x{}\nfunc f() {{}}",
            "\"\\(".repeat(n),
            ")\"".repeat(n)
        )
    };
    assert_eq!(
        names(&syms(&nest(lex::MAX_INTERPOLATION_DEPTH))),
        ["a", "f"]
    );
    assert!(errors(&nest(lex::MAX_INTERPOLATION_DEPTH + 1)));
    let deep = nest(300_000);
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || SwiftExtractor.extract(&deep).has_errors)
        .unwrap();
    assert!(h.join().unwrap());
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}import X\r\n\r\nstruct Ünï {\r\n\u{a0}let é: Int\u{3000}\r\n\u{a0}func ä() {}\r\n\u{a0}var b\u{2028}= 2\u{85}\r}\r\nfunc 名前() {}\r\nlet z = 1\r";
    let s = syms(src);
    assert_eq!(names(&s), ["Ünï", "é", "ä", "b", "名前", "z"]);
    assert_eq!(find(&s, "ä").3, "func ä() {}");
    assert_eq!(names(&syms("func f() {}\rlet z = 1\r")), ["f", "z"]);
    assert_eq!(names(&syms("let y = 1\rlet z = 1\r")), ["y"]);
    for src in [
        "\u{feff}class A",
        "class\u{feff}A",
        "class A\u{feff}{}",
        "func f() {}\r",
    ] {
        let s = syms(src);
        assert_eq!(s.len(), 1, "{src:?}");
        assert!(!s[0].3.starts_with('\u{feff}'));
    }
}

#[test]
fn depth_limit() {
    let n = MAX_DEPTH + 8;
    let src = format!("{}{}", "class A { ".repeat(n), "}".repeat(n));
    assert_eq!(syms(&src).len(), MAX_DEPTH);
    let deep = format!("{}{}", "struct A { ".repeat(300_000), "}".repeat(300_000));
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || SwiftExtractor.extract(&deep).symbols.len())
        .unwrap();
    assert_eq!(h.join().unwrap(), MAX_DEPTH);
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        SwiftExtractor.extract(&src);
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .expect("extraction took over 20 s")
}

/// Pathological shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn pathological_inputs_are_linear() {
    let shapes = [
        "{",
        "}",
        "(",
        ")",
        "[",
        "]",
        "<",
        ">",
        "\"",
        "\"\"\"",
        "#",
        "#\"",
        "\"#",
        "#/",
        "#/a",
        "/#",
        "`",
        "\\(",
        "\"\\(",
        "\"\"\"\\(",
        "/*",
        "*/",
        "/* /* */",
        "//",
        "@",
        "@a ",
        "@a(",
        ".",
        ";",
        ":",
        "=",
        "class ",
        "class A ",
        "class A {",
        "struct A<",
        "func ",
        "func f(",
        "func <",
        "var ",
        "let a = ",
        "private ",
        "class func ",
        "case ",
        "case a, ",
        "extension A.",
        "#if X\n",
        "enum E {",
        "init(",
        "\u{a0}",
        "\r",
        "é",
        "\u{feff}",
    ];
    for shape in shapes {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        let took = bounded(src);
        assert!(
            took < std::time::Duration::from_secs(5),
            "{shape:?}: {took:?}"
        );
    }
    let line = "struct A { let a: Int; func f() -> String { \"\\(a)\" } } ".repeat(70_000);
    let nested = format!(
        "let a = {}{}",
        "\"\\( \"\\(".repeat(100_000),
        ")\" )\"".repeat(100_000)
    );
    let modifiers = format!("{}func f() {{}}", "public ".repeat(200_000));
    let attributes = format!("{}func f() {{}}", "@A ".repeat(200_000));
    let cases = format!("enum E {{ case {} }}", "a, ".repeat(200_000));
    for src in [line, nested, modifiers, attributes, cases] {
        assert!(bounded(src) < std::time::Duration::from_secs(5));
    }
    let members: String = (0..100_000)
        .map(|i| format!("    func f{i}() {{}}\n"))
        .collect();
    let s = SwiftExtractor
        .extract(&format!("struct A {{\n{members}}}\n"))
        .symbols;
    assert_eq!(s.len(), 100_001);
}

#[test]
fn metadata() {
    assert_eq!(SwiftExtractor.language(), "swift");
    assert_eq!(SwiftExtractor.extensions(), ["swift"]);
    assert!(SwiftExtractor.version().starts_with("swift-scan-1+tok"));
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!|&.,:?\\\\\\- \t\n\ré名\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check(&src, &SwiftExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(class A \\{|struct B: P \\{|\\}|func f\\(\\) \\{|static func == \\(a: A\\)|var x = 1|let y: Int|enum E \\{|case a, b\\(Int\\)|protocol P \\{|extension A\\.B \\{|actor C \\{|init\\(\\)|deinit|subscript\\(i: Int\\)|typealias T = U|class func g\\(\\)|@available\\(\\*, unavailable\\)|private\\(set\\)|#if X|#else|#endif|\"\\\\\\(|\"\\\\\\( \"\\) \"|\\)\"|#\"|\"#|\"\"\"|#/a/#|`a b`|/\\* /\\*|\\*/|//c|\\{|\\(|\\)|<|>|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &SwiftExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..2500, noise in "[{}()\\[\\]<>;=\"'`$#/*@!|&.\\\\\t\n\r\u{feff}\u{a0}é]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &SwiftExtractor.extract(&src));
    }
}
