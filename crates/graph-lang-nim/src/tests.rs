use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.nim");

fn run(src: &str) -> Extraction {
    let out = NimExtractor.extract(src);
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
        assert!(d <= 3, "{s:?} at depth {d}");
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

/// `name->owner` of every symbol with an owner hint.
fn owners(src: &str) -> String {
    run(src)
        .symbols
        .iter()
        .filter_map(|s| Some(format!("{}->{}", s.name, s.owner.as_ref()?)))
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn fixture() {
    use SymbolKind::*;
    let src = SHAPES.replace("\r\n", "\n");
    let s = syms(&src);
    assert_eq!(
        triples(&s),
        [
            ("Color", Type, "enum"),
            ("red", Constant, "enum_value"),
            ("green", Constant, "enum_value"),
            ("blue", Constant, "enum_value"),
            ("Unit", Type, "type"),
            ("Meters", Type, "distinct"),
            ("Point", Type, "object"),
            ("x", Variable, "field"),
            ("y", Variable, "field"),
            ("tag", Variable, "field"),
            ("Shape", Type, "object"),
            ("name", Variable, "field"),
            ("type", Variable, "field"),
            ("kind", Variable, "field"),
            ("radius", Variable, "field"),
            ("w", Variable, "field"),
            ("h", Variable, "field"),
            ("ShapeKind", Type, "enum"),
            ("skCircle", Constant, "enum_value"),
            ("skRect", Constant, "enum_value"),
            ("skNone", Constant, "enum_value"),
            ("Pair", Type, "tuple"),
            ("first", Variable, "field"),
            ("second", Variable, "field"),
            ("third", Variable, "field"),
            ("Triple", Type, "tuple"),
            ("a", Variable, "field"),
            ("b", Variable, "field"),
            ("Drawable", Type, "concept"),
            ("area", Method, "proc"),
            ("Callback", Type, "type"),
            ("maxSides", Constant, "const"),
            ("usage", Constant, "const"),
            ("origin", Variable, "let"),
            ("counter", Variable, "var"),
            ("a", Variable, "var"),
            ("b", Variable, "var"),
            ("area", Function, "proc"),
            ("newShape", Function, "proc"),
            ("+", Function, "func"),
            ("name=", Function, "proc"),
            ("draw", Method, "method"),
            ("draw", Method, "method"),
            ("items", Function, "iterator"),
            ("toFloat", Function, "converter"),
            ("withShape", Function, "template"),
            ("dump", Function, "macro"),
            ("sep", Constant, "const"),
            ("open", Function, "proc"),
            ("sep", Constant, "const"),
            ("sep", Constant, "const"),
            ("Handle", Type, "type"),
            ("Hidden", Type, "object"),
            ("check", Function, "proc"),
            ("docs", Function, "task"),
            ("shape", Variable, "let"),
        ]
    );
    let kinds: std::collections::HashSet<&str> = s.iter().map(|x| x.2.as_str()).collect();
    assert_eq!(kinds.len(), LANG_KINDS.len());
    assert_eq!(find(&s, "red").3, "red = \"r\"");
    assert_eq!(find(&s, "blue").3, "blue = (5, \"b,c\")");
    assert_eq!(find(&s, "x").3, "x*");
    assert_eq!(find(&s, "y").3, "y*: T");
    assert_eq!(find(&s, "type").3, "`type`*: int");
    assert_eq!(find(&s, "kind").3, "kind*: ShapeKind");
    assert_eq!(find(&s, "radius").3, "radius: float");
    assert_eq!(find(&s, "h").3, "h: float");
    assert_eq!(find(&s, "third").3, "third: string");
    assert_eq!(find(&s, "origin").3, "origin = Point[int](x: 0, y: 0)");
    assert_eq!(find(&s, "counter").3, "counter {.threadvar.}: int");
    assert!(find(&s, "Shape").3.ends_with("else: discard"));
    assert!(find(&s, "usage").3.ends_with("discard\n\"\"\""));
    assert!(find(&s, "newShape").3.ends_with("Shape(name: name)"));
    assert!(
        find(&s, "name=").3.starts_with("proc `name=`*(")
            && find(&s, "name=").3.ends_with("= value")
    );
    assert!(find(&s, "docs").3.starts_with("task docs"));
    assert_eq!(
        owners(&src),
        "area->Shape newShape->Shape +->Point name=->Shape draw->Shape draw->Other items->Point toFloat->Meters withShape->Shape check->Hidden"
    );
}

#[test]
fn lexical_forms() {
    let lits = |src: &str| of_class(src, TokenClass::Literal);
    let comments = |src: &str| of_class(src, TokenClass::Comment);
    // Comments nest; a doc block closes only at `]##`.
    assert_eq!(
        comments("# a's\r\nx #[ b #[ \" ]# c ]# y ## d\n##[ e ]# ##[ f ]## ]## z #"),
        [
            "# a's",
            "#[ b #[ \" ]# c ]#",
            "## d",
            "##[ e ]# ##[ f ]## ]##",
            "#"
        ]
    );
    assert_eq!(comments("#[ a ##[ b ]## c ]# d"), ["#[ a ##[ b ]## c ]#"]);
    assert_eq!(comments("#[]# a #[#]# b"), ["#[]#", "#[#]#"]);
    // Strings: escapes, raw after a name, triple quotes.
    assert_eq!(
        lits(r#"a = "x\"y#"; b = "" & "\\""#),
        [r#""x\"y#""#, "\"\"", r#""\\""#]
    );
    assert_eq!(
        texts(r#"r"a\" re"\d""x\" fmt"{a}" R"\""#),
        [
            "r",
            r#""a\""#,
            "re",
            r#""\d""x\""#,
            "fmt",
            "\"{a}\"",
            "R",
            r#""\""#
        ]
    );
    assert_eq!(
        lits("\"\"\"a \"b\" \\\"\"\"\" & \"\"\"\"q\"\"\"\"\" x"),
        ["\"\"\"a \"b\" \\\"\"\"\"", "\"\"\"\"q\"\"\"\"\""]
    );
    assert_eq!(
        texts("fmt\"\"\"a\n#b\"\"\" c"),
        ["fmt", "\"\"\"a\n#b\"\"\"", "c"]
    );
    // Characters against number suffixes and `'` names.
    assert_eq!(
        lits(r#"'"' '\'' '\\' '\n' '\x41' '\065' 'é' '#' 1'u8 0xFF'i64 2.5'f32 1e-3'big"#),
        [
            "'\"'", r"'\''", r"'\\'", r"'\n'", r"'\x41'", r"'\065'", "'é'", "'#'", "1'u8",
            "0xFF'i64", "2.5'f32", "1e-3'big"
        ]
    );
    assert_eq!(
        texts("`'big` 'ab ' x"),
        ["`", "'", "big", "`", "'", "ab", "'", "x"]
    );
    // Numbers end before a range; `//` and `/*` are operators.
    assert_eq!(
        texts("0..n 1..<5 1.5e+3 1.x 0b1.x 10f32 a1 1-2 1.5.x"),
        [
            "0", ".", ".", "n", "1", ".", ".", "<", "5", "1.5e+3", "1", ".", "x", "0b1", ".", "x",
            "10f32", "a1", "1", "-", "2", "1.5", ".", "x"
        ]
    );
    assert_eq!(texts("a // b /* c"), ["a", "/", "/", "b", "/", "*", "c"]);
    // Backquotes are tokens of their own; the name in them is no keyword.
    assert_eq!(
        of_class("proc `type`*(x: y.end) = if", TokenClass::Keyword),
        ["proc", "if"]
    );
    assert_eq!(
        of_class("for i in 0..end: a", TokenClass::Keyword),
        ["for", "in", "end"]
    );
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "let a = \"open\nproc f() = discard",
        "let a = r\"open\\\nproc f() = discard",
        "let a = \"x\\\n\"",
        "let a = \"\"\"open\"\" \nproc f() = discard",
        "#[ open #[ x ]#\nproc f() = discard",
        "##[ open ]#\nproc f() = discard",
        "\"",
        "\"\\",
        "a\"\"\"",
    ] {
        assert!(errors(src), "{src}");
    }
    assert_eq!(texts("\"ab\r\nc"), ["\"ab", "c"]);
    for src in [
        "", "\u{feff}", "#", "'", "`", "'\\", "'\\'", "''", "'''", "#[]#", "{.", ".}",
    ] {
        assert!(!errors(src), "{src}");
    }
}

/// A `stdtmpl` file is text: the fallback tokens and no symbols.
#[test]
fn source_code_templates_are_text() {
    let src = "#? stdtmpl | standard\n#proc page(): string =\n<p title=\"x>it's</p>\n#end proc\n";
    let out = run(src);
    assert!(out.symbols.is_empty() && !out.has_errors);
    assert_eq!(out.tokens, graph_core::tokenizer::tokenize(src));
    // Other filters keep the code.
    assert_eq!(
        list("#? replace(sub = \"\\t\", by = \"  \")\nproc f() = discard"),
        "f:f/proc"
    );
}

/// Unmatched brackets are ignored: they cost no other declaration.
#[test]
fn unbalanced_brackets_are_ignored() {
    for (src, want) in [
        (
            "proc a() =\n  x(1\nproc b() = discard\nconst c = 1",
            "f:a/proc f:b/proc c/const",
        ),
        ("proc a(\nproc b() = discard", "f:a/proc f:b/proc"),
        (")]}\nproc a() = discard", "f:a/proc"),
        (
            "type A = object\n  a: (int\n  b: int\nproc c() = discard",
            "A/object a/field b/field f:c/proc",
        ),
        (
            "type A = tuple[a: int\nproc c() = discard",
            "A/tuple f:c/proc",
        ),
        (
            "type A = enum (\n  a\n  b",
            "A/enum a/enum_value b/enum_value",
        ),
        ("proc", ""),
        ("proc `", ""),
        ("proc `a", ""),
        ("proc ``", ""),
        ("proc `a\n`() = discard", ""),
        ("type", ""),
        ("type A", "A/type"),
        ("type A =", "A/type"),
        ("type A = ref", "A/type"),
        ("type A = object", "A/object"),
        ("type A = enum", "A/enum"),
        ("type A = tuple", "A/tuple"),
        ("type A = tuple[", "A/tuple"),
        ("type A = concept", "A/concept"),
        ("let", ""),
        ("let a", "a/let"),
        ("let a,", "a/let"),
        ("when", ""),
        ("when x:", ""),
        ("task", ""),
        ("task a,", "f:a/task"),
        ("case", ""),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

#[test]
fn routines() {
    for (src, want) in [
        ("proc a*()\nproc a*() = discard", "f:a/proc f:a/proc"),
        ("proc `[]=`*(x: A) = discard\nproc `==`(a, b: A): bool = true\nproc `$`*(a: A): string = \"\"\nproc `a b`() = discard", "f:[]=/proc f:==/proc f:$/proc f:ab/proc"),
        ("func a: int = 1\nproc b = discard\niterator c {.closure.} = discard\ntemplate d* = x", "f:a/func f:b/proc f:c/iterator f:d/template"),
        ("proc a*[T: SomeInteger; N: static int](x: array[N, T]): T {.inline, raises: [].} =\n  ## doc\n  x\nlet z = 1", "f:a/proc z/let"),
        // A signature over several lines, at any column.
        ("proc a(\n  x: int,\n  y: int\n): int =\n  let q = 1\nconst z = 1", "f:a/proc z/const"),
        ("proc a(x: int;\n       y: int): int\n    {.importc: \"a\",\n    cdecl.}\nconst z = 1", "f:a/proc z/const"),
        ("proc a() =\n  discard \"\"\"\nconst x = 1\n\"\"\"\n  let y = 1\nconst z = 1", "f:a/proc z/const"),
        // Comments and blank lines at column 1 inside a body.
        ("proc a() =\n  x()\n# c\n\n  let y = 1\n#[\n]#\n  proc b() = discard\nconst z = 1", "f:a/proc z/const"),
        // Anonymous routines and types are not declarations.
        ("foo(proc (x: int) = echo x)\nlet a = proc (x: int): int = x\nfoo:\n  proc (x: int) = discard", "a/let"),
        ("proc (x: int) = discard", ""),
        ("task a, \"b\":\n  exec \"c\"\ntask(x)\ntask = 1\ntask b", "f:a/task"),
        ("proc a() = discard; proc b() = discard", "f:a/proc"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    let s = syms("proc a(): int = 1;\nproc b() =\n  x # c\n\n# d\nproc c()");
    assert_eq!(find(&s, "a").3, "proc a(): int = 1");
    assert_eq!(find(&s, "b").3, "proc b() =\n  x");
}

#[test]
fn owner_hints() {
    let types = "type\n  A = object\n  B = enum b\n";
    for (code, want) in [
        ("proc f(a: A) = x", "f->A"),
        ("proc f(a, b: var A; c: int) = x", "f->A"),
        ("proc f(a: ref A) = x\nproc f(a: ptr A) = x", "f->A f->A"),
        ("proc f*[T](a: sink A[T]) = x", "f->A"),
        ("proc f(a: mod1.A) = x", "f->A"),
        ("proc f(a: A = A()) = x", "f->A"),
        ("proc f(T: typedesc[A], x: B) = x\nproc f(_: type A) = x", "f->A f->A"),
        ("proc f(a: openArray[A]) = x", ""),
        ("proc f(a: A or B) = x\nproc f(a: A | B) = x", ""),
        ("proc f(a: int, b: A) = x\nproc f(a: C) = x\nproc f(a = A()) = x\nproc f() = x\nproc f: A = x", ""),
        ("proc f(a: seq) = x\nproc f(a: typedesc) = x\nproc f(a: typedesc[A) = x", ""),
        ("proc f(a: B): A = x", "f->B"),
        ("proc `$`(a: `A`): string = x", "$->A"),
        ("method m(c: C) {.base.} = x\nmethod m(c: ref D) = x\nmethod m() = x", "m->C m->D"),
    ] {
        assert_eq!(owners(&format!("{types}{code}")), want, "{code}");
    }
}

#[test]
fn types() {
    for (src, want) in [
        ("type A = object\n  a: int\n  b: int\nlet c = 1", "A/object a/field b/field c/let"),
        ("type\n  A* = ref object of RootObj # c\n  B* {.packed.} [T] = ptr object {.inheritable.}\n    x: T\n  C = A", "A/object B/object x/field C/type"),
        ("type A =\n  object\n    a: int", "A/object a/field"),
        ("type\n  A = object of B\n    a, b*, `c d`: int = 1\n    e {.x: 1.}: f", "A/object a/field b/field cd/field e/field"),
        ("type A = object\n  a,\n   b: int\n  c: tuple[x: int]\n  d: proc (e: int): int", "A/object a/field b/field c/field d/field"),
        // Case objects and `when`.
        ("type A = object\n  case a: bool\n  of true: b: int\n  of false:\n    case c: B\n    of x, y: discard\n    of z:\n      d: int\n    else: e: int\n  f: int", "A/object a/field b/field c/field d/field e/field f/field"),
        ("type A = object\n  case a: bool of true: b: int\n  c: int", "A/object a/field b/field c/field"),
        ("type A = object\n  when x: a: int\n  elif y: b: int\n  else:\n    c: int\n  d: int", "A/object a/field b/field c/field d/field"),
        ("type A = object\n  case\n  of\n  when x\n  a: int", "A/object a/field"),
        // Enums.
        ("type A = enum a, b = 2, c", "A/enum a/enum_value b/enum_value c/enum_value"),
        ("type A = enum\n  a = 1 shl\n    2\n  b = 1 +\n  2,\n  c {.deprecated.}, d {.x.} = \"d\"\n  `e f` = (1, \"x\") g", "A/enum a/enum_value b/enum_value c/enum_value d/enum_value ef/enum_value"),
        // Tuples, concepts, other types.
        ("type A = tuple[a, b: int, c: seq[int]; d: (int, int)]\ntype B = tuple[int, string]", "A/tuple a/field b/field c/field d/field B/tuple"),
        ("type A = tuple\n  a: int\n  b: int", "A/tuple a/field b/field"),
        ("type\n  A = concept x, type T\n    x.foo is int\n    proc b(x: A)\n    iterator c(x: A): int\n    for d in x:\n      discard\n  B = int", "A/concept m:b/proc m:c/iterator B/type"),
        ("type\n  A = distinct int\n  B = int | float\n  C = proc (x: int): int {.cdecl.}\n  D {.importc: \"d\".} = (int, int)\n  E = ref A\n  F[T: int] = seq[T]", "A/distinct B/type C/type D/type E/type F/type"),
        ("type A {.importc.}\ntype B x\ntype 1 = 2", "A/type"),
        // `type` in an expression.
        ("type(a) is int\nlet b = type(c)\nproc d() = discard", "b/let f:d/proc"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    let s = syms("type A = object\n  a*: seq[\n    int]\n  # c\n  case b*: bool # d\n  of true: c: int\ntype E = enum\n  x = 1, ## d\n  y ## e");
    assert_eq!(find(&s, "a").3, "a*: seq[\n    int]");
    assert_eq!(find(&s, "b").3, "b*: bool");
    assert_eq!(find(&s, "x").3, "x = 1");
    assert_eq!(find(&s, "y").3, "y");
}

#[test]
fn constants_and_variables() {
    for (src, want) in [
        (
            "const a* = 1\nlet b: int = 2\nvar c, d* {.x.}: int",
            "a/const b/let c/var d/var",
        ),
        (
            "const\n  a = 1\n  # c\n  b = @[\n1,\n2]\n  c = f(x):\n    y\nlet d = 1",
            "a/const b/const c/const d/let",
        ),
        (
            "var\n    a: int\n    b = proc () =\n      let c = 1\nvar d: int",
            "a/var b/var d/var",
        ),
        (
            "let a = 1; let b = 2; var c = 3\nlet d = 1;",
            "a/let b/let c/var d/let",
        ),
        ("let (a, b) = f()\nlet _ = f()\nvar c = 1", "c/var"),
        ("let a = if x: 1\n        else: 2\nlet b = 1", "a/let b/let"),
        ("let a = block:\n  let b = 1\n  b\nlet c = 1", "a/let c/let"),
        (
            "using\n  a: int\n  b: int\nusing c: int\nvar d = 1",
            "d/var",
        ),
        ("let a, b = 1", "a/let b/let"),
        ("let let = 1\nvar `var` = 1\nlet x y", "var/var"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    let s = syms("let a, b = 1 # c\nvar d {.x.}, e*: int;");
    assert_eq!(find(&s, "a").3, "a");
    assert_eq!(find(&s, "b").3, "b = 1");
    assert_eq!(find(&s, "d").3, "d {.x.}");
    assert_eq!(find(&s, "e").3, "e*: int");
}

/// Module-level `when` branches are module level; other blocks hide their
/// variables only.
#[test]
fn blocks() {
    let decls = "  type A = int\n  const b = 1\n  let c = 1\n  proc d() = discard\n";
    let all = "A/type b/const c/let f:d/proc";
    let some = "A/type f:d/proc";
    for (head, want) in [
        ("when x:\n", all.to_string()),
        ("when x: discard\nelse:\n", all.to_string()),
        ("when x:\n  a()\nelif y:\n", all.to_string()),
        ("block:\n", some.to_string()),
        ("if x:\n  a()\nelse:\n", some.to_string()),
        ("case x\nof 1:\n", some.to_string()),
        ("try:\n  a()\nexcept:\n", some.to_string()),
        ("static:\n", some.to_string()),
        ("suite \"x\":\n", some.to_string()),
        ("foo()\nwhen x:\n", all.to_string()),
        ("if x:\n  a()\nwhen x:\n", all.to_string()),
    ] {
        assert_eq!(list(&format!("{head}{decls}")), want, "{head}");
        let after = format!("{head}{decls}let z = 1");
        assert_eq!(list(&after), format!("{want} z/let"), "{head}");
    }
    for (src, want) in [
        (
            "when x:\n  when y:\n    const a = 1\n  else:\n    const b = 1\nelse:\n  let c = 1",
            "a/const b/const c/let",
        ),
        (
            "when x:\n  if y:\n    let a = 1\n  else:\n    let b = 1\n  let c = 1",
            "c/let",
        ),
        (
            "if x:\n  when y:\n    let a = 1\n    proc b() = discard",
            "f:b/proc",
        ),
        (
            "when x: const a = 1\nelif y: let b = 1\nelse: proc c() = discard",
            "a/const b/let f:c/proc",
        ),
        ("if x: a()\nelse: let b = 1", ""),
        (
            "when x: type A = object\n  a: int\nlet b = 1",
            "A/object a/field b/let",
        ),
        ("when x: when y: let a = 1; let b = 2", "a/let b/let"),
        ("when f(a: 1): let b = 1", "b/let"),
        (
            "suite \"s\":\n  test \"t\":\n    let a = 1\n    proc b() = discard",
            "f:b/proc",
        ),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

/// NimScript and Nimble files, the old INI form of a `.nimble` file included.
#[test]
fn nimble_files() {
    let src = "# Package\nversion       = \"0.1.0\"\nsrcDir = \"src\"\nrequires \"nim >= 1.0\", \"x\"\n\nbefore install:\n  exec \"a\"\n\ntask test, \"Runs the tests\":\n  exec \"nim c -r tests/a.nim\"\nproc f() = discard\n";
    assert_eq!(list(src), "f:test/task f:f/proc");
    let ini = "[Package]\nname          = \"a\"\ndescription   = \"it's a \\\"b\\\"\"\n\n[Deps]\nRequires: \"nim >= 0.9\"\n";
    assert_eq!(list(ini), "");
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}const a = \"né\"\r\ntype\r\n  Bü* = object # é\r\n    ñ: int\u{3000}\r\n    c: int\u{85}\r\nlet d\u{a0}= 'é'\r\nproc 名() =\r\n  discard\r\nlet e = 1\r";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "Bü", "ñ", "c", "d", "名", "e"]);
    assert_eq!(find(&s, "ñ").3, "ñ: int");
    assert_eq!(find(&s, "d").3, "d\u{a0}= 'é'");
    assert_eq!(find(&s, "名").3, "proc 名() =\r\n  discard");
    assert!(!syms("\u{feff}proc a() = x")[0].3.starts_with('\u{feff}'));
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("type T = object\n", "  of a,\n", ""),
    ("type T = object\n", "  of a,\n", "  b: c"),
    ("type T = enum\n", "a ", ""),
    ("type T = enum\n", "a `", ""),
    ("type T = object\n", "  a,\n", ""),
    ("type T = tuple\n", "  a,\n", ""),
    ("type T = object\n", "  a, b\n", ""),
    ("", "\"", ""),
    ("", "\"\\\"", ""),
    ("\"", "\\\"", ""),
    ("a\"", "\"\"", ""),
    ("", "a\"", ""),
    ("", "\"\"\"", ""),
    ("", "\"\"\" ", ""),
    ("", "\"\"\"\n", ""),
    ("", "a\"\"\"", ""),
    ("", "'", ""),
    ("", "\\'", ""),
    ("", "'\\", ""),
    ("", "'a", ""),
    ("", "1'", ""),
    ("", "1'a", ""),
    ("", "`", ""),
    ("", "`\n", ""),
    ("", "proc `", ""),
    ("", "proc `\n", ""),
    ("proc `", "a ", ""),
    ("proc `", "a ", "`() = x"),
    ("", "#[", ""),
    ("", "##[", ""),
    ("", "#[ ]#", ""),
    ("", "#[ ##[ ]#", ""),
    ("", "#", ""),
    ("", "#\n", ""),
    ("", "0.", ""),
    ("", "1e+", ""),
    ("", "\r", ""),
    ("", "\n", ""),
    ("", "(", ""),
    ("", ")", ""),
    ("", "(", ")"),
    ("", "{.", ""),
    ("", "[", ""),
    ("", "(\n", ""),
    ("", "a\n", ""),
    ("", "when ", ""),
    ("", "when a: ", ""),
    ("", "when a:\n", ""),
    ("", "else: ", ""),
    ("", "of a:\n", ""),
    ("", "proc ", ""),
    ("", "proc\n", ""),
    ("", "proc a", ""),
    ("", "proc a\n", ""),
    ("", "proc a(", ""),
    ("", "proc a(\n", ""),
    ("proc a(", "a, ", ""),
    ("proc a(", "a, ", ": b) = x"),
    ("proc a(b: ", "var ", "c) = x"),
    ("proc a(b: ", "a.", "c) = x"),
    ("", "proc a[", ""),
    ("", "type ", ""),
    ("", "type\n", ""),
    ("", "type\n a\n", ""),
    ("type\n", " A = int\n", ""),
    ("", "type A = object\n", ""),
    ("type A = object\n", " a: int\n", ""),
    ("type A = object\n", " a, b\n", ""),
    ("type A = object\n ", "a, ", ": int"),
    ("type A = object\n ", "a,\n ", ": int"),
    ("type A = object\n ", "of a: ", ""),
    ("type A = object\n ", "case a: b of c: ", ""),
    ("type A = object\n", " case\n", ""),
    ("type A = object\n", " of\n", ""),
    ("type A = object\n", " of x:\n", ""),
    ("type A = ", "ref ", "object"),
    ("type A ", "{.x.} ", "= object"),
    ("type A = enum ", "a, ", ""),
    ("type A = enum\n", " a\n", ""),
    ("type A = enum\n", " a =\n", ""),
    ("type A = enum ", "= ", ""),
    ("type A = tuple[", "a, ", "]"),
    ("type A = tuple[", "a: b, ", "]"),
    ("type A = tuple[", "a, ", "b: int]"),
    ("type A = concept\n", " proc a\n", ""),
    ("type A = concept\n", " a\n", ""),
    ("", "let a = 1; ", ""),
    ("", "let a = 1\n", ""),
    ("", "let a, ", ""),
    ("let ", "a, ", ""),
    ("", "let\n a, b\n", ""),
    ("", "let (", ""),
    ("", "task a, ", ""),
    ("", "task a,\n", ""),
    ("", ";", ""),
    ("let a = 1", ";", ""),
    ("proc a() = 1", ";", ""),
    ("", "\u{e9}", ""),
    ("", "\u{a0}", ""),
    ("", "\u{feff}", ""),
];

/// Lines nested ever deeper: no recursion, no rescans.
#[test]
fn deep_indentation_is_linear() {
    for unit in [
        "when a:\n",
        "block:\n",
        "a\n",
        "proc a() =\n",
        "else:\n",
        "type A = object\n",
    ] {
        let src: String = (0..1_400)
            .map(|i| format!("{}{unit}", " ".repeat(i)))
            .collect();
        assert!(bounded(src) < std::time::Duration::from_secs(5), "{unit}");
    }
    let src: String = (0..1_000)
        .map(|i| format!("{}when a:\n", " ".repeat(i)))
        .collect();
    assert_eq!(
        list(&format!("{src}{}let b = 1", " ".repeat(1_000))),
        "b/let"
    );
}

/// Pieces that open, continue or close a form, for [`pairs_timing`].
const PIECES: &[&str] = &[
    "\"",
    "\"\"\"",
    "\\\"",
    "a\"",
    "'",
    "\\",
    "1'",
    "`",
    "#[",
    "]#",
    "##[",
    "]##",
    "#",
    "\n",
    "\n ",
    "\r\n",
    "(",
    ")",
    "[",
    "]",
    "{.",
    ".}",
    ":",
    "= ",
    ", ",
    "; ",
    "a",
    "\na ",
    "\nproc a(",
    "\nproc `",
    " proc b() =",
    "\nmethod m*(a: ",
    "\ntype A = object\n",
    "\ntype\n  B = enum\n",
    " a, b",
    " c: int",
    "\n case d: e",
    "\n of f: ",
    "\n  when g: ",
    "\nwhen h: ",
    "\nelse: ",
    "\nblock:\n ",
    "\nlet i, ",
    "\nconst\n j = ",
    "tuple[",
    "concept\n ",
    "ref ",
    "var ",
    "\ntask t, ",
    "é",
    "a,",
    "a, ",
    "a*",
    "a: int",
    "of a: ",
    "case a: int",
    "object",
    "proc a",
    " = object",
    "a = 1",
    "import a",
];

/// What a run of pieces may stand in.
const HEADS: &[&str] = &[
    "",
    "type T = object\n",
    "type T = tuple\n",
    "type T = enum\n",
    "type T = concept x\n",
    "type\n",
    "const\n",
    "let ",
    "proc f(",
];

const HEADS_OF_RUNS: (&str, &str) = ("let a = a", "\nlet b = 1");

/// Defaults without a type, labels over several lines, values without commas.
#[test]
fn fields_and_values_of_other_shapes() {
    for (src, want) in [
        ("type A = object\n  n* = 32\n  a, b = 1\n  c {.x.} = f(\n    1)\n  d: int", vec!["A", "n", "a", "b", "c", "d"]),
        ("type A = object\n  case k: K\n  of k1,\n    k2:\n    x: int\n  of k3, k4,\n     k5: y: int\n  else: z: int\n  w: int", vec!["A", "k", "x", "y", "z", "w"]),
        ("type A = object\n  case k: K\n  of k1,\n    k2: nil\n  of k3,\n    k4: discard\n  of k5: x: int", vec!["A", "k", "x"]),
        ("type A = object\n  when a or\n      b:\n    x: int\n  y: int", vec!["A", "x", "y"]),
        ("type A = object\n  of a,\n  b,\nlet c = 1", vec!["A", "c"]),
        ("type E = enum\n  fA fB, fC\n  fD = 2, fE\n  `f F` fG\nlet c = 1", vec!["E", "fA", "fB", "fC", "fD", "fE", "fF", "fG", "c"]),
    ] {
        assert_eq!(names(&syms(src)), want, "{src}");
    }
    let s = syms("type A = object\n  n* = 32\n  m: int");
    assert_eq!(s[1].3, "n* = 32");
}

/// Names over several lines, with a type or (broken code) without one.
#[test]
fn field_names_over_lines() {
    for (body, want) in [
        (
            "  a,\n  b,\n  c: int\n  d: int",
            vec!["T", "a", "b", "c", "d"],
        ),
        ("  a,\n  b\n  d: int", vec!["T", "d"]),
        (
            "  a,\n  case b: int\n  of 1: c: int\n  d: int",
            vec!["T", "b", "c", "d"],
        ),
        ("  a,\n  b,", vec!["T"]),
    ] {
        let src = format!("type T = object\n{body}\n");
        assert_eq!(names(&syms(&src)), want, "{src}");
    }
}

/// Shapes that decide where a declaration ends or whose level it is.
#[test]
fn ends_and_levels() {
    // Code after a multi-line string goes on on the string's line.
    let s = syms("const\n    a = \"\"\"x\n\"\"\" & z\n    b = 2\n");
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(s[0].3, "a = \"\"\"x\n\"\"\" & z");
    let s = syms("type E = enum\n  a = 1 or\n    2\n  b = 1 +\n    2\n  c\n");
    assert_eq!(names(&s), ["E", "a", "b", "c"]);
    assert_eq!(s[2].3, "b = 1 +\n    2");
    assert_eq!(s[1].3, "a = 1 or\n    2");
    for (src, want) in [
        (
            "type A = object\n  a: int\n  case k: K\n    of x: b: int\n    of y:\n      c: int\n    else: d: int\n  e: int",
            "A/object a/field k/field b/field c/field d/field e/field",
        ),
        ("type A = int; const b = 1; type C = enum d, e", "A/type b/const C/enum d/enum_value e/enum_value"),
        ("let (a, b) = f()\nlet c = type(x)\ntype(x).f()\nvar (d, e) = (1, 2)", "c/let"),
        ("case x\nof 1:\n  let a = 1\nelse:\n  let b = 1\nlet c = 1", "c/let"),
        ("try:\n  let a = 1\nexcept E:\n  let b = 1\nfinally:\n  let d = 1\nlet c = 1", "c/let"),
        ("when x:\n  let a = 1\nelif y:\n  let b = 1\nelse:\n  let c = 1\nif x:\n  let d = 1\nelse:\n  let e = 1", "a/let b/let c/let"),
        ("\u{feff}#? stdtmpl | standard\n#proc f() =\nlet a = 1", ""),
        ("# not stdtmpl\nlet a = 1", "a/let"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        NimExtractor.extract(&src);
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
    let scanners: &[Extract] = &[|s| NimExtractor.extract(s)];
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
                .spawn(move || NimExtractor.extract(&src).tokens.len())
                .unwrap();
            assert!(h.join().is_ok(), "{p:?}");
        }
    }
}

#[test]
fn metadata() {
    assert_eq!(NimExtractor.language(), "nim");
    assert_eq!(NimExtractor.extensions(), ["nim", "nims", "nimble"]);
    assert!(NimExtractor.version().starts_with("nim-scan-1+tok"));
}

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &NimExtractor.extract(src));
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
        check(&src, &NimExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(proc a\\(|proc a\\* = |proc `\\+`\\*\\(|func b\\(x: A\\): int = |method m\\(s: A\\) = |iterator i\\[T\\]\\(|template t|macro u |converter v|proc |type\n|type |type A = |A\\* = |object|ref object of B|enum|tuple|tuple\\[|concept|distinct |const\n|const |let |var |var\n|using |when x: |when x:|elif y:|else:|else: |of a: |case k: B|block:|if x:|for i in 0\\.\\.n: |task t, |import |a\\*, b: int|a: int|c = 1|d|`e f`|``|`|\\{\\.x\\.\\}|\\{\\.|\\.\\}|\"s\\\\\"\"|\"|r\"\\\\\"|fmt\"|\"\"\"|\"\"\"|'\"'|'\\\\''|'|1'u8|#\\[|\\]#|##\\[|\\]##|# c|## d|\\(|\\)|\\[|\\]|: |= |,|, |;|\\*|\\.|é|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n|\n  |\n  |\n  |\n    |\n    |\n      | | | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &NimExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..6000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &NimExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..6000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &NimExtractor.extract(&src));
        check(&SHAPES[..a], &NimExtractor.extract(&SHAPES[..a]));
    }
}
