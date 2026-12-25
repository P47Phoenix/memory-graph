use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.lua");

fn run(src: &str) -> Extraction {
    let out = LuaExtractor.extract(src);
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

fn owner_of(src: &str, name: &str) -> Option<String> {
    let out = run(src);
    out.symbols
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{name}"))
        .owner
        .clone()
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
        assert!(d <= 2 * MAX_DEPTH + 2, "{s:?} at depth {d}");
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
            ("M", Type, "table"),
            ("DEFAULTS", Variable, "table"),
            ("new", Method, "function"),
            ("area", Method, "function"),
            ("describe", Method, "function"),
            ("clamp", Function, "local function"),
            ("inner", Function, "local function"),
            ("Palette", Type, "table"),
            ("pick", Method, "function"),
            ("nested", Type, "table"),
            ("mix", Method, "function"),
            ("update", Function, "function"),
        ]
    );
    assert!(find(&s, "area").3.starts_with("function M:area()"));
    assert!(find(&s, "area").3.ends_with("return 0\nend"));
    assert!(find(&s, "describe").3.starts_with("M.describe = function"));
    assert!(find(&s, "describe").3.ends_with("self.size)\nend"));
    assert_eq!(find(&s, "M").3, "local M = {}");
    assert_eq!(owner_of(SHAPES, "new").as_deref(), Some("M"));
    assert_eq!(owner_of(SHAPES, "area").as_deref(), Some("M"));
    assert_eq!(owner_of(SHAPES, "describe").as_deref(), Some("M"));
    assert_eq!(owner_of(SHAPES, "update"), None);
}

#[test]
fn function_forms() {
    use SymbolKind::*;
    let s = syms("function f() end\nlocal function g() end\nh = function() end\nlocal k = function(a) return a end\n");
    assert_eq!(
        triples(&s),
        [
            ("f", Function, "function"),
            ("g", Function, "local function"),
            ("h", Function, "function"),
            ("k", Function, "local function"),
        ]
    );
    assert_eq!(s[0].3, "function f() end");
    assert_eq!(s[3].3, "local k = function(a) return a end");
}

#[test]
fn dotted_names_and_owners() {
    use SymbolKind::*;
    // `a.b.c`: named `c`, owner `b` only when `b` is a table of the file.
    let s = syms("function a.b.c() end\n");
    assert_eq!(triples(&s), [("c", Function, "function")]);
    assert_eq!(owner_of("function a.b.c() end\n", "c"), None);
    let src = "local b = {}\nfunction a.b.c() end\n";
    assert_eq!(owner_of(src, "c").as_deref(), Some("b"));
    // A colon method is a Method even without a table.
    let s = syms("function obj:go() end\n");
    assert_eq!(triples(&s), [("go", Method, "function")]);
    assert_eq!(owner_of("function obj:go() end", "go"), None);
    // A table is a Type when it owns functions, else a Variable.
    let s = syms("Cfg = { a = 1 }\nMod = {}\nfunction Mod.x() end\n");
    assert_eq!(
        triples(&s),
        [
            ("Cfg", Variable, "table"),
            ("Mod", Type, "table"),
            ("x", Method, "function"),
        ]
    );
    // `M.sub = {}` is a table named `sub`.
    let s = syms("local M = {}\nM.sub = { f = function() end }\n");
    assert_eq!(
        triples(&s),
        [
            ("M", Variable, "table"),
            ("sub", Type, "table"),
            ("f", Method, "function"),
        ]
    );
}

#[test]
fn review_shapes() {
    // An assigned function field takes its table as owner.
    let src = "local b = {}\na.b.e = function() end\n";
    assert_eq!(owner_of(src, "e").as_deref(), Some("b"));
    // A `function` without parentheses is no symbol; the next one is.
    let s = syms("function name_without_parens\nfunction real() end\n");
    assert_eq!(names(&s), ["real"]);
    assert_eq!(find(&s, "real").3, "function real() end");
    // An unterminated short string is an error that ends at its line: the
    // next line's strings are read as strings.
    let out = run("local s = \"unterminated\nfunction f() return \"x\" end\n");
    assert!(out.has_errors);
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(lits, ["\"unterminated", "\"x\""]);
}

#[test]
fn tables_only_outside_functions() {
    let s = syms("function f()\n  local t = {}\n  local g = function() end\nend\n");
    assert_eq!(names(&s), ["f", "g"]);
    let s = syms("if x then\n  T = {}\nend\n");
    assert_eq!(names(&s), ["T"]);
}

#[test]
fn nested_functions_are_found() {
    let s = syms(
        "local function outer()\n  local function inner()\n    function deep() end\n  end\nend\n",
    );
    assert_eq!(names(&s), ["outer", "inner", "deep"]);
    // Inside an anonymous function too.
    let s = syms("pcall(function()\n  local function helper() end\nend)\n");
    assert_eq!(names(&s), ["helper"]);
    let s = syms("setup({ on_attach = function() local function k() end end })\n");
    assert_eq!(names(&s), ["k"]);
}

#[test]
fn block_matching() {
    // Every block kind closes properly before the next function.
    let src = "function a()\n  if x then y() elseif z then w() else v() end\n  while c do c = c - 1 end\n  for i = 1, 2 do end\n  for k, v in pairs(t) do end\n  do local q = 1 end\n  repeat n = n + 1 until n > 3\nend\nfunction b() end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert!(s[0].3.ends_with("until n > 3\nend"));
    assert_eq!(s[1].3, "function b() end");
    // `repeat ... until` holding a function.
    let s = syms("repeat local f = function() end until true\nfunction g() end\n");
    assert_eq!(names(&s), ["f", "g"]);
}

#[test]
fn end_in_strings_and_comments() {
    let src = "function f()\n  local s = \"end\" .. 'end' .. [[end]] .. [==[ ]] end ]==]\n  -- end\n  --[[ end ]]\n  --[=[ end\n end ]=]\nend\nfunction g() end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["f", "g"]);
    assert_eq!(s[1].3, "function g() end");
}

#[test]
fn long_brackets() {
    let out = run("x = [==[ a ]] ]=] ]==] y = 1");
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(lits, ["[==[ a ]] ]=] ]==]", "1"]);
    // `[=` without a second `[` is code.
    let out = run("t[=x]");
    assert!(out.tokens.iter().all(|t| t.class != TokenClass::Literal));
    // `t[ [[s]] ]` indexes by a long string.
    let out = run("t[ [[s]] ]");
    assert!(out.tokens.iter().any(|t| t.text == "[[s]]"));
    // A long comment, and `--[` that is not one.
    let out = run("--[==[ a\n]] ]==] x\n--[ y\nz");
    let texts: Vec<&str> = out.tokens.iter().map(|t| t.text.as_str()).collect();
    assert_eq!(texts, ["--[==[ a\n]] ]==]", "x", "--[ y", "z"]);
}

#[test]
fn short_strings_and_escapes() {
    let out = run("a = 'it\\'s' b = \"q\\\"q\" c = \"x\\z\n   y\" d = 'l1\\\nl2' e = '\\\\'");
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        lits,
        [
            "'it\\'s'",
            "\"q\\\"q\"",
            "\"x\\z\n   y\"",
            "'l1\\\nl2'",
            "'\\\\'"
        ]
    );
    assert!(!out.has_errors);
}

#[test]
fn floor_division_and_length_are_code() {
    let out = run("x = a // b /* c */ #t");
    assert!(out.tokens.iter().all(|t| t.class != TokenClass::Comment));
    let s = syms("local x = a // b\nfunction f() end\n");
    assert_eq!(names(&s), ["f"]);
}

#[test]
fn unterminated_forms_are_errors() {
    assert!(errors("x = 'open\nfunction f() end"));
    assert!(errors("x = \"open"));
    assert!(errors("x = [[ open"));
    assert!(errors("x = [==[ open ]=]"));
    assert!(errors("--[[ open\nfunction f() end"));
    assert!(!errors("-- [[ not long\nfunction f() end"));
    assert!(!errors("x = '\\''"));
}

#[test]
fn shebang_and_bom() {
    let s = syms("#!/usr/bin/lua\nfunction f() end\n");
    assert_eq!(names(&s), ["f"]);
    let s = syms("\u{feff}#!/usr/bin/lua\nfunction f() end\n");
    assert_eq!(names(&s), ["f"]);
    // `#` elsewhere is the length operator.
    let s = syms("n = #t\nfunction f() end\n");
    assert_eq!(names(&s), ["f"]);
}

#[test]
fn missing_end_spans_the_header() {
    let s = syms("function f(a, b)\n  return a\nfunction g() end\n");
    // `f`'s `end` is taken by `g`, so `g` lies inside `f`'s block; `f` is
    // unclosed and spans its header.
    assert!(names(&s).contains(&"f"));
    let f = find(&s, "f");
    assert_eq!(f.3, "function f(a, b)");
}

#[test]
fn tricky_but_valid() {
    // (source, expected names)
    let cases: &[(&str, &[&str])] = &[
        (
            "return {\n  up = function(c) end,\n  sub = { down = function() end },\n}\n",
            &["up", "sub", "down"],
        ),
        ("function f() end", &["f"]),
        ("function f(...) return ... end", &["f"]),
        ("local function f() end local function g() end", &["f", "g"]),
        ("function M.a.b() end", &["b"]),
        ("function M:m(x) return self end", &["m"]),
        ("local M <const> = {}\nfunction M.f() end", &["M", "f"]),
        ("local f <close> = function() end", &["f"]),
        ("x = 1 y = function() end", &["y"]),
        ("f() g = function() end", &["g"]),
        ("t = {} t.x = function() end", &["t", "x"]),
        ("a = b == function() end", &[]),
        ("a.b.c = function() end", &["c"]),
        ("a = {}; b = {}", &["a", "b"]),
        ("return { f = function() end }", &["f"]),
        ("M = { [1] = function() end, ['k'] = 2 }", &["M"]),
        (
            "M = { f = function() end; g = function() end }",
            &["M", "f", "g"],
        ),
        (
            "M = { inner = { deep = { x = 1 } } }",
            &["M", "inner", "deep"],
        ),
        ("M = { function() local function h() end end }", &["M", "h"]),
        ("local a, b = function() end, 2", &[]),
        ("goto continue ::continue::", &[]),
        ("for i = 1, 10 do local function f() end end", &["f"]),
        ("while true do break end function g() end", &["g"]),
        ("if a then elseif b then else end function g() end", &["g"]),
        ("repeat until true function g() end", &["g"]),
        ("do do do end end end function g() end", &["g"]),
        ("s = [[ function x() end ]] function g() end", &["g"]),
        ("s = 'function x() end' function g() end", &["g"]),
        ("-- function x() end\nfunction g() end", &["g"]),
        ("--[[ function x() end ]] function g() end", &["g"]),
        (
            "local t = setmetatable({}, { __index = function(t, k) return k end })",
            &[],
        ),
        ("obj:method(function() end)", &[]),
        ("print(function() end)", &[]),
        ("local x = (function() return 1 end)()", &[]),
        (
            "function f() return function() end end function g() end",
            &["f", "g"],
        ),
        ("local function f() end -- trailing\n", &["f"]),
        ("local\nfunction\nf\n(\n)\nend", &["f"]),
        ("function f()\nend\n\n\nfunction g()\nend", &["f", "g"]),
        ("M.f = function() end M.g = function() end", &["f", "g"]),
        ("local é = 1 function ö() end", &["ö"]),
        ("x = a < b and c > d function g() end", &["g"]),
        ("x = 0x1F function g() end", &["g"]),
        ("x = 1e-3 function g() end", &["g"]),
        ("x = a ~= b function g() end", &["g"]),
        ("function t.end_() end", &["end_"]),
    ];
    for (src, want) in cases {
        let s = syms(src);
        let got = names(&s);
        assert_eq!(got, want.to_vec(), "{src}");
    }
}

#[test]
fn keywords_are_marked() {
    let out = run("local function f() return nil end");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["local", "function", "return", "nil", "end"]);
    // A Lua 5.1 field named like a later keyword (`t.goto`, `t:goto()`)
    // is a name.
    let out = run("t.goto = 1\nt:goto()\nlocal goto = 1\ngoto(x)\nx = goto\n");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["local"]);
    // `goto label` is the statement.
    let out = run("goto continue\n::continue::\n");
    assert!(out
        .tokens
        .iter()
        .any(|t| t.text == "goto" && t.class == TokenClass::Keyword));
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = format!(
        "{}{}",
        "local function f() ".repeat(300_000),
        "end ".repeat(300_000)
    );
    let h = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || LuaExtractor.extract(&deep).symbols.len())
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
        LuaExtractor.extract(&src);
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
        "[[",
        "]]",
        "[=",
        "[==[",
        "]==]",
        "]=",
        "--",
        "--[[",
        "--[==[",
        "\"",
        "'",
        "\\",
        "`",
        "function ",
        "function f(",
        "local ",
        "local function ",
        "end ",
        "do ",
        "if ",
        "repeat ",
        "until ",
        "x = ",
        "x = {",
        "x = function() ",
        "M.",
        "M:",
        "a.b.",
        "= ",
        "==",
        "\u{a0}",
        "\r",
        "é",
        "\u{feff}",
        "\u{2028}",
        "#",
    ];
    for shape in shapes {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        let took = bounded(src);
        assert!(
            took < std::time::Duration::from_secs(5),
            "{shape:?}: {took:?}"
        );
    }
    let line = "local function f(a) if a then return [[x]] end end ".repeat(70_000);
    let tables = format!("M = {}{}", "{ a = ".repeat(100_000), "} ".repeat(100_000));
    let eqs = format!("x = [{}[ ]{}", "=".repeat(500_000), "]=".repeat(300_000));
    for src in [line, tables, eqs] {
        assert!(bounded(src) < std::time::Duration::from_secs(5));
    }
    let members: String = (0..100_000)
        .map(|i| format!("function M.f{i}() end\n"))
        .collect();
    let s = LuaExtractor
        .extract(&format!("local M = {{}}\n{members}"))
        .symbols;
    assert_eq!(s.len(), 100_001);
}

#[test]
fn metadata() {
    assert_eq!(LuaExtractor.language(), "lua");
    assert_eq!(LuaExtractor.extensions(), ["lua"]);
    assert!(LuaExtractor.version().starts_with("lua-scan-1+tok"));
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
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`#/*@!~|&.,:?\\\\\\- \t\n\rré名\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check(&src, &LuaExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(function f\\(\\) |local function g\\(\\) |end |M = \\{|\\}|local M = \\{\\}|function M\\.f\\(\\) |function M:m\\(\\) |x = function\\(\\) |M\\.y = function\\(\\) |f = function|if x then |elseif y then |else |do |while x do |for i = 1, 2 do |repeat |until x |\\[\\[|\\]\\]|\\[==\\[|\\]==\\]|--\\[\\[|--|'|\"|\\\\z|\\\\|,|;|\\(|\\)|=|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &LuaExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..1500, noise in "[{}()\\[\\]<>;=\"'`#/*@!|&.\\\\\t\n\r\u{feff}\u{a0}é-]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &LuaExtractor.extract(&src));
    }
}
