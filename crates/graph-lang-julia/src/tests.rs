use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.jl");

fn run(src: &str) -> Extraction {
    let out = JuliaExtractor.extract(src);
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
            ("Shapes", Module, "module"),
            ("MAX_SIDES", Constant, "const"),
            ("ORIGIN", Constant, "const"),
            ("UNIT", Constant, "const"),
            ("TABLE", Constant, "const"),
            ("AbstractShape", Type, "abstract_type"),
            ("Handle", Type, "primitive_type"),
            ("Color", Type, "enum"),
            ("red", Constant, "enum_value"),
            ("green", Constant, "enum_value"),
            ("blue", Constant, "enum_value"),
            ("Kind", Type, "enum"),
            ("solid", Constant, "enum_value"),
            ("dashed", Constant, "enum_value"),
            ("Circle", Type, "struct"),
            ("radius", Variable, "field"),
            ("name", Variable, "field"),
            ("Circle", Method, "function"),
            ("Circle", Method, "function"),
            ("Options", Type, "struct"),
            ("width", Variable, "field"),
            ("tags", Variable, "field"),
            ("Empty", Type, "struct"),
            ("area", Function, "function"),
            ("area", Function, "function"),
            ("scale!", Function, "function"),
            ("render", Function, "function"),
            ("+", Function, "function"),
            ("show", Function, "function"),
            ("==", Function, "function"),
            ("Circle", Method, "function"),
            ("∇f", Function, "function"),
            ("shape", Function, "macro"),
            ("compat", Function, "function"),
            ("compat", Function, "function"),
            ("Inner", Module, "baremodule"),
            ("f", Function, "function"),
        ]
    );
    let kinds: std::collections::HashSet<&str> = s.iter().map(|x| x.2.as_str()).collect();
    assert_eq!(kinds.len(), LANG_KINDS.len());
    let shapes = &find(&s, "Shapes").3;
    assert!(shapes.starts_with("module Shapes") && shapes.ends_with("\nend\n\nend"));
    assert_eq!(find(&s, "ORIGIN").3, "const ORIGIN");
    assert_eq!(find(&s, "UNIT").3, "UNIT = (0.0, 0.0),\n    1.5e-3");
    assert!(find(&s, "TABLE").3.ends_with("lookup\nend"));
    assert_eq!(
        find(&s, "AbstractShape").3,
        "abstract type AbstractShape{T<:Real} end"
    );
    assert_eq!(find(&s, "green").3, "green = 2");
    assert_eq!(find(&s, "solid").3, "solid = 1");
    assert_eq!(find(&s, "width").3, "const width::Int = 1");
    assert_eq!(
        find(&s, "tags").3,
        "tags::Vector{String} = [\"a\", \"end\"]"
    );
    assert!(find(&s, "Options")
        .3
        .starts_with("Base.@kwdef mutable struct"));
    assert_eq!(
        find(&s, "area").3,
        "@doc raw\"The area, \\pi r^2.\" area(c::Circle) = π * c.radius^2"
    );
    assert!(
        find(&s, "scale!").3.starts_with("@inline function")
            && find(&s, "scale!").3.ends_with("c\nend")
    );
    assert_eq!(find(&s, "∇f").3, "∇f(x)::Float64 = x' * x");
    assert!(find(&s, "shape").3.ends_with("end\n    end\nend"));
    assert_eq!(owners(&src), "Circle->Circle");
}

#[test]
fn lexical_forms() {
    let lits = |src: &str| of_class(src, TokenClass::Literal);
    let comments = |src: &str| of_class(src, TokenClass::Comment);
    assert_eq!(
        comments("# a's\r\nx #= b #= \" =# # c =# y #=# z =# #"),
        ["# a's", "#= b #= \" =# # c =#", "#=# z =#", "#"]
    );
    // Strings and commands, with nested interpolations; over lines.
    assert_eq!(
        lits(r#""a\"$(f("b)", '"', x'))c" "$x $" `ls $(g(`x`))` "\$(" "\\""#),
        [
            r#""a\"$(f("b)", '"', x'))c""#,
            "\"$x $\"",
            "`ls $(g(`x`))`",
            r#""\$(""#,
            r#""\\""#
        ]
    );
    assert_eq!(
        lits("\"a\nb\" \"\"\"c \"d\" $(\"\"\"e\"\"\") \\\"\"\"\" \"\" ```x`y```"),
        [
            "\"a\nb\"",
            "\"\"\"c \"d\" $(\"\"\"e\"\"\") \\\"\"\"\"",
            "\"\"",
            "```x`y```"
        ]
    );
    // Prefixed strings are raw, with flags; not after a keyword.
    assert_eq!(
        texts(r#"r"a$(\""i raw"\\" M.big"1" foo`$(` r"""a"$("""s return"$(x)" in"a""#),
        [
            "r",
            r#""a$(\""i"#,
            "raw",
            r#""\\""#,
            "M",
            ".",
            "big",
            "\"1\"",
            "foo",
            "`$(`",
            "r",
            r#""""a"$("""s"#,
            "return",
            "\"$(x)\"",
            "in",
            "\"a\""
        ]
    );
    assert_eq!(texts("x \"a\"b"), ["x", "\"a\"", "b"]);
    // Characters against adjoints.
    assert_eq!(
        lits(
            r"'a' '\'' '\\' '\u2200' '\xe2\x88\x80' 'é' ''' '#' f('b') in'c' return'd' x∈'e' 'f'..'g' x='h'"
        ),
        [
            "'a'",
            r"'\''",
            r"'\\'",
            r"'\u2200'",
            r"'\xe2\x88\x80'",
            "'é'",
            "'''",
            "'#'",
            "'b'",
            "'c'",
            "'d'",
            "'e'",
            "'f'",
            "'g'",
            "'h'"
        ]
    );
    for src in [
        "a' * b'",
        "f(x)'y'",
        "a[1]'b'",
        "{a}'b'",
        "a''b'",
        "a.'b'",
        "x₂'b'",
        "∇'b'",
        "a[end]'b'",
        "x̂'b'",
        "end'b'",
        "a'",
    ] {
        assert_eq!(
            lits(src).iter().filter(|t| t.contains('\'')).count(),
            0,
            "{src}"
        );
    }
    assert_eq!(texts("'ab' x"), ["'", "ab", "'", "x"]);
    // Numbers and what follows them.
    assert_eq!(
        texts("1:n 2x 1.5e-3im 1_000 0x1f.8p-3 0b1 0o7y 1f0 3e 1..2 1. 2.x 0xg a1 1-2 5_x 1E+5 7f"),
        [
            "1",
            ":",
            "n",
            "2",
            "x",
            "1.5e-3",
            "im",
            "1_000",
            "0x1f.8p-3",
            "0b1",
            "0o7",
            "y",
            "1f0",
            "3",
            "e",
            "1",
            ".",
            ".",
            "2",
            "1",
            ".",
            "2",
            ".",
            "x",
            "0",
            "xg",
            "a1",
            "1",
            "-",
            "2",
            "5",
            "_x",
            "1E+5",
            "7",
            "f"
        ]
    );
    assert_eq!(texts("a // b /* c"), ["a", "/", "/", "b", "/", "*", "c"]);
    // Reserved words, but not names, symbols and macros.
    assert_eq!(
        of_class("x.end :end @if (:for) a[1:end] b...end A::if :a c[x:end] c[f(x):end] y.z:end end:end true!=x end!", TokenClass::Keyword),
        ["end", "end", "if", "end", "end", "end", "end", "end", "true"]
    );
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "a = \"open\nf(x) = 1",
        "a = \"\"\"open\"\"\nf(x) = 1",
        "a = `open\nf(x) = 1",
        "a = \"$(open\"\nf(x) = 1",
        "a = \"$(f(\"x\")\nf(x) = 1",
        "#= open #= x =#\nf(x) = 1",
        "a = r\"open\\\"\nf(x) = 1",
        "\"",
        "\"\\",
        "\"$(",
        "\"$(\"",
        "#=",
    ] {
        assert!(errors(src), "{src}");
    }
    for src in [
        "",
        "\u{feff}",
        "#",
        "'",
        "''",
        "'\\",
        "\"\"",
        "\"$\"",
        "\"\"\"\"\"\"",
        "end",
        ")",
        "@",
        "x'",
    ] {
        assert!(!errors(src), "{src}");
    }
}

#[test]
fn interpolation_depth_cap() {
    let nest = |n: usize| format!("a = {}x{}\nf(x) = 1", "\"$(".repeat(n), ")\"".repeat(n));
    assert_eq!(names(&syms(&nest(lex::MAX_INTERPOLATION_DEPTH))), ["f"]);
    assert!(errors(&nest(lex::MAX_INTERPOLATION_DEPTH + 1)));
    let deep = nest(200_000);
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || JuliaExtractor.extract(&deep).has_errors)
        .unwrap();
    assert!(h.join().unwrap());
}

/// Words that end or open a block, and the same words used otherwise: the
/// function after each piece is found, and the function around it whole.
#[test]
fn blocks_and_the_words_that_are_none() {
    for code in [
        "a[end]",
        "a[end - 1, begin]",
        "a[begin:end]",
        "a[f(end)][(end)]",
        "a[min(end, 3)]",
        "f(a)[end]",
        "a[b[end]:end]",
        "a[begin+1:end]'",
        "a[if x 1 else 2 end]",
        "a[begin x end]",
        "a[[i for i in 1:end]]",
        "[x for x in y if x > 0]",
        "[x[end] for x in y for z in x]",
        "[(x, y)\n for x in a, y in b\n if x]",
        "sum(x for x in y)",
        "sum(f(x)... for x in y)",
        "Dict(k => v for (k, v) in y)",
        "[f! for f! in g]",
        "[x' for x in y]",
        "[\"a\" for _ in 1:3]",
        "[∇ for ∇ in y]",
        "[if a b else c end for x in y]",
        "[begin z = x; z end for x in y]",
        "T[x for x in y]",
        "(if a b else c end)",
        "(for i in 1:3 g(i) end)",
        "f(@static if a b else c end)",
        "[let y = x; y end for x in z]",
        "f(x, begin 1 end)",
        "(a; for i in b c end)",
        "g(function (x) x end, 1)",
        "g(function (x)\n if x 1 end\n end)",
        "x = :end",
        "x = (:if, :for, :function)",
        "x.end = a.function",
        "end!(x); if!(x); x = begin!",
        "x = !y; if !y end",
        "x == :begin && :end",
        "quote if $x end end",
        ":(if x end)",
        "x ? :a : :end",
        "map(x) do y; y end",
        "open(f) do io\n for l in io end\n end",
        "try a catch e b finally c end",
        "try a catch; b end",
        "let x = 1, y = 2; x end",
        "while true break end",
        "if a b elseif c d else e end",
        "f = function (x) x end",
        "f = function g(x) x end",
        "x -> begin x end",
        "@threads for i in 1:3 end",
        "@foo x begin end",
        "type = 1; mutable = 2; abstract = type",
        "abstract(type)",
        "for i = 1:3, j = 1:3 end",
        "a[1, :]; a[:, end]; a[:]",
        "x = cond ? a[end] : b",
        "@view a[1:end-1]",
        "return",
        "[1 2; 3 4][end]",
        "(a, b...)...",
        "a.b[end].c[end]",
        "{end}",
        "global x = 1; local y",
    ] {
        let src = format!("function a(x)\n    {code}\nend\nfunction b(x) end");
        let s = syms(&src);
        assert_eq!(names(&s), ["a", "b"], "{code}");
        assert_eq!(
            s[0].3,
            src.strip_suffix("\nfunction b(x) end").unwrap(),
            "{code}"
        );
        // Also as a statement of a module.
        let src = format!("module M\n{code}\nb(x) = 1\nend\nc(x) = 1");
        let s = syms(&src);
        assert_eq!(names(&s), ["M", "b", "c"], "{code}");
        assert!(s[0].3.ends_with("b(x) = 1\nend"), "{code}");
    }
}

#[test]
fn unbalanced_brackets_and_blocks() {
    for (src, want) in [
        ("function a(x\nb(x) = 1", "f:a/function f:b/function"),
        (
            "function a(x)\n  if y\nend\nb(x) = 1",
            "f:a/function f:b/function",
        ),
        ("end\nend\n)\n]\na(x) = 1", "f:a/function"),
        ("x = (1\na(x) = 1\nstruct B end", "f:a/function B/struct"),
        ("module A\nb(x) = 1", "A/module f:b/function"),
        (
            "module A\n)\nb(x) = 1\nend\nstruct C end",
            "A/module f:b/function C/struct",
        ),
        ("module A\ntype\nB\nb(x) = 1\nend", "A/module f:b/function"),
        ("struct A\n  a::Int", "A/struct"),
        ("a = [x for (y in z]\nb(x) = 1", "f:b/function"),
        ("const a = (1\nconst b = 2", "a/const b/const"),
        ("const a = ", "a/const"),
        ("const a = )", "a/const"),
        ("a(x) =", "f:a/function"),
        ("a(x) = )\nb(x) = 1", "f:a/function f:b/function"),
        ("@enum", ""),
        ("@enum A", "A/enum"),
        ("@enum(", ""),
        ("@enum(A", ""),
        ("@enum A begin", "A/enum"),
        ("@enum A begin b", "A/enum b/enum_value"),
        ("@enum A b =", "A/enum b/enum_value"),
        ("@enum A::", "A/enum"),
        ("@enum 1", ""),
        ("function", ""),
        ("function end", ""),
        ("function a", "f:a/function"),
        ("function Base.", ""),
        ("function Base.:", ""),
        ("function (", ""),
        ("function (a::", ""),
        ("function (a::)(x) end", ""),
        ("struct", ""),
        ("struct end", ""),
        ("mutable", ""),
        ("module", ""),
        ("abstract type", ""),
        ("abstract type A", "A/abstract_type"),
        ("const", ""),
        ("global const", ""),
        ("macro", ""),
        ("@", ""),
        ("@a", ""),
        ("@a @b", ""),
        ("a.", ""),
        ("a.@", ""),
        ("f(x)::", ""),
        ("f(x) where", ""),
        ("var\"\"(x) = 1", ""),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    let s = syms("module A\n)\ntype\nB\nend\nx");
    assert_eq!(s[0].3, "module A\n)\ntype\nB\nend");
}

#[test]
fn functions() {
    for (src, want) in [
        // Long forms.
        ("function f(x::T)::T where {T<:Real} x end", "f:f/function"),
        ("function f(x,\n  y)\n  x end\nfunction g end", "f:f/function f:g/function"),
        ("function M.N.f(x) end\nfunction Base.:-(x) end\nfunction Base.:(<:)(x, y) end\nfunction +(x, y) end\nfunction (+)(x) end\nfunction !(x) end", "f:f/function f:-/function f:<:/function f:+/function f:+/function f:!/function"),
        ("function Foo{T}(x) where T end\nfunction f! end\nfunction var\"a b\"(x) end\nfunction x̂(y) end\nfunction ∂₁f(x) end", "f:Foo/function f:f!/function f:a b/function f:x̂/function f:∂₁f/function"),
        ("function (x) x end\nfunction (x, y)\n x end\nfunction ((x, y),) x end\nfunction $f(x) end", ""),
        // Short forms.
        ("f(x) = x\nf(x)::Int = x\nf(x) where T = x\nf(x::T)::T where {T} = x\nf(x) where T<:A where S>:B = x", "f:f/function f:f/function f:f/function f:f/function f:f/function"),
        ("M.f(x) = 1\nBase.:+(a, b) = 1\nBase.:(==)(a, b) = 1\n+(a, b) = 1\n√(x) = 1\n(∘)(f, g) = 1\nBase.:∈(a) = 1\n-(a) = 1; !(a) = 1\n(:)(a, b) = 1\nf!(x) = 1\nFoo{T}(x) where T = 1\n.+(a, b) = 1", "f:f/function f:+/function f:==/function f:+/function f:√/function f:∘/function f:∈/function f:-/function f:!/function f::/function f:f!/function f:Foo/function f:.+/function"),
        // `!` anywhere in a name, also after a reserved word.
        ("f!_g(x) = 1\nfunction export!(x) end\nconst end! = 1\nf!!(x) = x!=1\nbegin! = 1\ng(x) = 1", "f:f!_g/function f:export!/function end!/const f:f!!/function f:g/function"),
        ("∇f(x) = 1\nf′(x) = 1\n∑ᵢ(x) = 1\n😀(x) = 1\nα₂!(x) = 1", "f:∇f/function f:f′/function f:∑ᵢ/function f:😀/function f:α₂!/function"),
        ("f() = 1; g() = 2\nbegin h() = 3 end", "f:f/function f:g/function f:h/function"),
        // None of these.
        ("f(x) == y\nf(x) => y\nf(x) += 1\nf(x) .= 1\nf(x) ≤ 1\nf(x).a = 1\nf(x)[1] = 1\nf(x), b = 1\nf (x) = 1\nx = f(y)\na[f(x)] = 1\nf(x)::T\nf(x) where T\nf.(x) = 1\n:(f(x)) = 1\n$f(x) = 1\n-x(y) = 1\n(x, y) = 1\n(a)(b) = 1\nf(x) <= 1\nf(x) != 1\nf(x)::T <= 3\nf(x)::T += 3\nf(x)::T == 3\nf(x) |> g(y) = 1\nx + f(y) = 1", ""),
        ("f(x)::T,\nf(x)::T,\ng(x) = 1\nh(x)::T = 1", "f:g/function f:h/function"),
        ("f(x)\n= 1\ng(x) = 1", "f:g/function"),
        ("f(x)\nf(x)::\n= 1\ng(x)::T = 1\nh(x) where T = 1", "f:g/function f:h/function"),
        // Local ones.
        ("function f(x)\n  g(y) = 1\n  function h(z) end\n  const c = 1\n  struct S end\nend", "f:f/function"),
        ("f(x) = begin\n  g(y) = 1\nend\nf(x) = let\n  g(y) = 1\nend\nh(x) = map(x) do y\n  g(y) = 1\nend", "f:f/function f:f/function f:h/function"),
        ("x = let\n  g(y) = 1\nend\nfoo(x) do y\n  g(y) = 1\nend\nquote\n  g(y) = 1\nend\nx = function (a)\n  g(y) = 1\nend", ""),
        // Macros.
        ("macro m(x) end\nmacro m_str(s, f=\"\")\n  s end\n@inline f(x) = 1\nBase.@pure @noinline function g(x) end\n@m(1) h(x) = 1\n@foo(x)\n@foo f(x)\n@foo\ni(x) = 1", "f:m/macro f:m_str/macro f:f/function f:g/function f:h/function f:i/function"),
        ("@. f(x) = x^2\n@. x = f(y)\n\"doc\" g(x) = 1\n\"\"\"doc\"\"\" @inline function h(x) end\n\"doc\" const c = 1\n\"doc\" x\n\"a\" * f(x)", "f:f/function f:g/function f:h/function c/const"),
        ("@doc \"a\" f(x) = 1\n@doc raw\"\"\"b\n\"\"\"\nfunction g end\n@memoize Dict function h(x) end\n@foo bar struct S end", "f:f/function f:g/function f:h/function S/struct"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

/// The expression of a short form or a constant: where it ends.
#[test]
fn expressions_end() {
    for (src, end) in [
        ("f(x) = x", "x"),
        ("f(x) = x # c", "x"),
        ("f(x) =\n    # c\n    x + 1", "x + 1"),
        ("f(x) = a +\n  b", "b"),
        ("f(x) = a &&\n  b ||\n  c", "c"),
        ("f(x) = a ? b :\n  c", "c"),
        ("f(x) = a ?\n  b : c", "c"),
        ("f(x) = a |>\n  b", "b"),
        ("f(x) = a ∘\n  b", "b"),
        ("f(x) = a \\\n  b", "b"),
        ("f(x) = a in\n  b", "b"),
        ("f(x) = (a\n  + b)", "b)"),
        ("f(x) = if a\n b\nelse\n c\nend", "end"),
        ("f(x) = g(x) do y\n y\nend", "end"),
        ("f(x) = g(x);", "g(x)"),
        ("f(x) = :+", ":+"),
        ("f(x) = (:+,\n  1)", "1)"),
        ("f(x) = :a", ":a"),
        ("f(x) = x...", "x..."),
        ("f(x) = x.in", "x.in"),
        ("f(x) = x.where", "x.where"),
        ("f(x) = :in", ":in"),
        ("f(x) = f!", "f!"),
        ("f(x) = x'", "x'"),
        ("f(x) = ∇", "∇"),
        ("f(x) = \"\"\"\na\n\"\"\"", "\"\"\""),
        ("f(x) = y -> y + 1", "+ 1"),
        ("f(x) = y = 1", "y = 1"),
        ("f(x)::T where {T} =\n  x::T", "x::T"),
    ] {
        for (a, b) in [
            (src.to_string(), "f"),
            (src.replacen("f(x)", "const f", 1), "f"),
        ] {
            if a.contains("const f::T") {
                continue;
            }
            let whole = format!("{a}\ng(y) = 1");
            let s = syms(&whole);
            assert_eq!(names(&s), [b, "g"], "{a}");
            assert!(
                s[0].3.ends_with(end) && s[0].3.len() + 2 >= a.trim_end_matches(" # c").len(),
                "{a}: {}",
                s[0].3
            );
        }
    }
}

#[test]
fn owner_hints_of_callable_types() {
    for (src, want) in [
        ("(f::Foo)(x) = 1", "Foo->Foo"),
        ("(f::M.Foo{T})(x) where T = 1", "Foo->Foo"),
        ("(::Foo)(x) = 1", "Foo->Foo"),
        ("function (f::Foo)(x) end", "Foo->Foo"),
        (
            "function (::Type{Foo})(x) end\n(::Type{<:Bar{T}})(x) where T = 1",
            "Foo->Foo Bar->Bar",
        ),
        ("(::Type{T})(x) = 1", "T->T"),
        ("Base.show(io) = 1\nFoo(x) = 1", ""),
    ] {
        assert_eq!(owners(src), want, "{src}");
    }
}

#[test]
fn types_and_constants() {
    for (src, want) in [
        ("struct A end\nstruct A{T} <: B{T} end\nmutable struct C\n a\n b::Int; c\n d::T = 1\n const e::Int\nend", "A/struct A/struct C/struct a/field b/field c/field d/field e/field"),
        ("struct A <:\n   B\n  a\nend", "A/struct a/field"),
        ("struct A{T,\n  S}\n  @atomic a::T\n  # c\n  \"\"\"doc\"\"\"\n  b::S\n  A() = new()\n  function A(x)\n    y::Int = 1\n  end\n  A(x, y) where T = new()\n  c::Vector{\n Int}\nend", "A/struct a/field b/field m:A/function m:A/function m:A/function c/field"),
        ("struct A a end\nstruct B{T} <: M.C{T} b::T; c end\nstruct D <: E d::Int end\nstruct F{T} f(x) = 1 end", "A/struct a/field B/struct b/field c/field D/struct d/field F/struct m:f/function"),
        ("struct A; a; b::Int; end\n@kwdef struct B\n  a = 1\n  b = f(1,\n   2)\nend", "A/struct a/field b/field B/struct a/field b/field"),
        ("abstract type A end\nabstract type M{T} <: N end\nprimitive type P <: Q 8 end", "A/abstract_type M/abstract_type P/primitive_type"),
        ("typegroup\n  struct A\n    b::B\n  end\n  \"doc\"\n  mutable struct B end\nend\nf(x) = 1\ntypegroup struct C end end\n@eval typegroup\n \"d\"\n struct D end\nend\ntypegroup = 3\nif typegroup end\ng(x) = 1", "A/struct b/field B/struct f:f/function C/struct D/struct f:g/function"),
        ("@eval Base module A\n  b(x) = 1\nend\n@eval A const b = 1\n@eval A mutable struct S\n  a\nend\n@eval A abstract type T end\n@eval A macro m() end\n@foo a where b\n@foo x return y\nc(x) = 1", "A/module f:b/function b/const S/struct a/field T/abstract_type f:m/macro f:c/function"),
        // Before Julia 0.6.
        ("type A\n  a::Int\nend\nimmutable B; b; end\nabstract C\ntype M{T<:Real} <: N.O{T} # c\n  c::T\nend\ntype P end\ntype Q <: R; end\nf(x) = 1", "A/struct a/field B/struct b/field M/struct c/field P/struct Q/struct f:f/function"),
        // Aliases with parameters and operators.
        ("const V{T} = Array{T, 1}\nconst M{T<:Real,\n  N}::Type = 1\nconst a, W{T} = 1, 2\nconst ≅ = isequal\nconst .. = 1; const ∘ = 2\nconst X{T}\nconst x = 1\nconst ≥ = >=\n\nf(x) = 1\nconst ⊕ = ∘\nf(x) = 1\nconst p = +\nf(x) = +\nf(x) = 1 +\n  2\nconst q =\n  1\nconst r = a.b' *\n f(x) = 1\nconst ∈ = in\n∉(x, y) = !∈(x, y)\nconst s = a in\n b", "V/const M/const a/const W/const ≅/const ../const ∘/const x/const ≥/const f:f/function ⊕/const f:f/function p/const f:f/function f:f/function q/const r/const ∈/const f:∉/function s/const"),
        ("@enum A b c\n@enum A::Int8 b=1 c=-2 d = f(x, 1) e\n@enum A begin\n  b\n  c = 0x1 # d\n  d; e\nend\n@enum(A, b, c = 2)\nf(x) = 1", "A/enum b/enum_value c/enum_value A/enum b/enum_value c/enum_value d/enum_value e/enum_value A/enum b/enum_value c/enum_value d/enum_value e/enum_value A/enum b/enum_value c/enum_value f:f/function"),
        // Constants.
        ("const a = 1; const b = 2\nconst c::Int = 3\nconst d, e = 1, 2\nglobal const g = 1\nconst global h = 1\n@m const i = 1", "a/const b/const c/const d/const e/const g/const h/const i/const"),
        ("const a\nconst (a, b) = 1\nconst a::Int\nx = 1\nx::Int = 1\nglobal y = 1\nconst a == 1\nconst b = 1", "b/const"),
        ("const a = x == 1 ? 2 : 3\nconst b = Dict(\n  :end => 1,\n)\nconst c = [\nx for x in y\n]\nconst α̂ = 1", "a/const b/const c/const α̂/const"),
        ("const f = function (x)\n  const g = 1\nend\nconst h = quote\n const i = 1\nend", "f/const h/const"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    assert_eq!(
        list("@enum(E, a=1,b=2)\nif x; f(x) = 1 else g(x) = 2 end\nh(x) = 1"),
        "E/enum a/enum_value b/enum_value f:f/function f:g/function f:h/function"
    );
    assert_eq!(find(&syms("@enum(E, a=1,b=2)"), "a").3, "a=1");
    assert_eq!(
        find(&syms("if x; f(x) = 1 else g(x) = 2 end"), "f").3,
        "f(x) = 1"
    );
    let s = syms("struct A\n  a::Int # c\n  b\nend\n@enum E x = -1 y=1<<2 z");
    assert_eq!(find(&s, "a").3, "a::Int");
    assert_eq!(find(&s, "b").3, "b");
    assert_eq!(find(&s, "x").3, "x = -1");
    assert_eq!(find(&s, "y").3, "y=1<<2");
    assert_eq!(find(&s, "E").3, "@enum E x = -1 y=1<<2 z");
}

/// In broken code too, nothing starts in a block and ends after it.
#[test]
fn nothing_goes_past_the_end_of_its_block() {
    for (code, want) in [
        ("module M\n@foo x end function g end", vec!["M"]),
        ("module M\n@foo x = end a function g end", vec!["M"]),
        ("module M\nconst a::T end = 1", vec!["M"]),
        ("module M\nf(x)::T end = 1", vec!["M"]),
        ("module M\nf(x) where T end = 1", vec!["M"]),
    ] {
        let s = syms(code);
        assert_eq!(names(&s), want, "{code}");
    }
}

/// A macro alone on its line is no part of the declaration on the next, and
/// a literal word before a macro's block does not hide the block.
#[test]
fn macros_before_declarations() {
    let s = syms("@foo\nf(x) = 1\n@foo a true begin\n  g(x) = 1\nend\ntypegroup mutable struct S\n  a\nend end\nh(x) = 1");
    assert_eq!(names(&s), ["f", "g", "S", "a", "h"]);
    assert_eq!(find(&s, "f").3, "f(x) = 1");
}

/// A block's condition and its first declaration on one line.
#[test]
fn declarations_after_a_condition() {
    for (src, want) in [
        ("if c struct T end end\nf(x) = 1", "T/struct f:f/function"),
        ("@static if c(1) struct T a::Int end else mutable struct U end end", "T/struct a/field U/struct"),
        ("if a == 1 mutable struct T end end\nif c const x = 1 end\nif c[end] function f end end", "T/struct x/const f:f/function"),
        ("if c abstract type T end end\nif c macro m() end end", "T/abstract_type f:m/macro"),
        ("let x = function f(y) y end\nend\nf(x) = 1", "f:f/function"),
        // Prose, as in files of expected output.
        ("if c\nend\nnot a valid function name\nfailed to expand macro. This\nx struct T end", ""),
        ("x = if c struct T end end\nx = y ? function () 1 end : 2\nif c do struct T end end end", ""),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    assert_eq!(
        find(&syms("let\nglobal @inline function f(x) end\nend"), "f").3,
        "global @inline function f(x) end"
    );
    assert_eq!(
        syms("global @a\nfunction f(x) end")[0].3,
        "function f(x) end"
    );
    let s = syms("if a mutable struct T end end");
    assert_eq!(s[0].3, "mutable struct T end");
}

/// `x(t) = 0.0` is a variable with a default in these macros.
#[test]
fn symbolic_variables() {
    for m in VARIABLE_MACROS {
        for at in ["", "M.", "A.B."] {
            for args in [
                "x(t) = 0.0",
                "t x(t) = 0.0 y(t) = 1, [unit = u]",
                "X(t) Y(t) = 1.0",
                "(x(t))[1:3] = 0.0",
                "x(t) = 0.0,\n  y(t) = 1",
                "begin\n  x(t) = 0.0\n  y(t) = 1, [a = 1]\nend",
                "model begin\n  x(t) = 0.0\nend",
                "",
            ] {
                let src = format!("{at}@{m} {args}\nf(x) = 1\nbegin {at}@{m} {args} end\ng(x) = 1");
                assert_eq!(list(&src), "f:f/function f:g/function", "{src}");
            }
            let src = format!("{at}@{m}(x(t) = 0.0)\n{at}@{m}(begin\n  x(t) = 0.0\nend)\nf(x) = 1");
            assert_eq!(list(&src), "f:f/function", "{src}");
        }
    }
    for (src, want) in [
        (
            "@inline f(x) = 1\nBase.@inline g(x) = 1",
            "f:f/function f:g/function",
        ),
        (
            "@memoize Dict f(x) = 1\n@memoize A.B{C} g(x) = 1",
            "f:f/function f:g/function",
        ),
        ("@variables x(t) = 0; f(x) = 1", "f:f/function"),
        ("variables(t) = 1\nx.variables = 2", "f:variables/function"),
        (
            "macro variables(xs...)\nend\nfunction parameters(x) end",
            "f:variables/macro f:parameters/function",
        ),
        // Any other macro: a capitalized call may be a variable as well.
        ("@m X(t) Y(t) = 1.0\n@m LRU(a=1) f(x) = 1", ""),
        (
            "global @variables x(t) = 1\n@a :b @variables x(t) = 1\n@a T M.@variables x(t) = 1",
            "",
        ),
        (
            "@mtkmodel M begin\n  @parameters begin\n    a(t) = 1\n  end\n  f(x) = 1\nend",
            "f:f/function",
        ),
        // Documented limits.
        ("if c f(x) = 1 end", ""),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

/// No interpolation in a string with a prefix, and where some spans end.
#[test]
fn review_mutants() {
    for src in [
        "f(x) = raw\"$(\"\ng(x) = 1",
        "f(x) = r\"\"\"$(\"\"\"\ng(x) = 1",
        "const a = raw\"$(x\"\ng(x) = 1",
    ] {
        assert!(!JuliaExtractor.extract(src).has_errors, "{src}");
        assert_eq!(syms(src).last().unwrap().3, "g(x) = 1", "{src}");
    }
    let s = syms("@enum(T, a, b)\nf(x) = 1");
    assert_eq!(
        (find(&s, "T").3.as_str(), find(&s, "b").3.as_str()),
        ("@enum(T, a, b)", "b")
    );
    assert_eq!(
        syms("f(x) = x isa\n  Int\ng(x) = 1")[0].3,
        "f(x) = x isa\n  Int"
    );
}

/// The arguments of a macro are on its line, but for its brackets.
#[test]
fn macro_arguments() {
    for (src, want) in [
        ("@nospecialize\n@inline f(x) = 1", "f=@inline f(x) = 1"),
        ("@a @b\n@a\n\nf(x) = 1", "f=f(x) = 1"),
        ("@doc\n\"d\" f(x) = 1", "f=f(x) = 1"),
        ("@doc\nraw\"d\" f(x) = 1", ""),
        ("@a(\n1) f(x) = 1", "f=@a(\n1) f(x) = 1"),
        ("@a x + begin\n  f(x) = 1\nend\ng(x) = 1", "g=g(x) = 1"),
        ("Base.@constprop :aggressive f(x) = 1", "f=Base.@constprop :aggressive f(x) = 1"),
        ("@assume_effects :total !:nothrow @inline @b(1) g(x::T) where T = 1", "g=@assume_effects :total !:nothrow @inline @b(1) g(x::T) where T = 1"),
        ("@a :b @c\nf(x) = 1\n@a :b @c(1)\n@a :b @enum E a\n@a :b @c function g(x) end", "f=f(x) = 1 g=@a :b @c function g(x) end"),
        ("@assume_effects :total !:nothrow g(x::T) where T = 1", "g=@assume_effects :total !:nothrow g(x::T) where T = 1"),
        ("@memoize Dict{Any, M.B} f(x) = 1\n@memoize LRU(maxsize = 1) g(x) = 1\n@eval Base.C h(x) = 1", "f=@memoize Dict{Any, M.B} f(x) = 1 h=@eval Base.C h(x) = 1"),
        ("@a !\n@b f(x) = 1\n@a ! :b f(x) = 1", "f=@b f(x) = 1"),
        ("@a @ x\n@a :b @ f(x) = 1\n@a @(1)\nf(x) = 1", "f=f(x) = 1"),
        // Lists of variables, and what is no definition.
        ("@variables t x(t) = 1\n@a :b c\n@a :b f(x)\n@a T + f(x) = 1\n@a T\nf(x) = 1", "f=f(x) = 1"),
        ("struct S\n  @a :b S(x) = new(x)\n  @a c::Int\nend", "S=struct S\n  @a :b S(x) = new(x)\n  @a c::Int\nend S=@a :b S(x) = new(x) c=@a c::Int"),
    ] {
        let got: Vec<String> = syms(src).iter().map(|s| format!("{}={}", s.0, s.3)).collect();
        assert_eq!(got.join(" "), want, "{src}");
    }
}

/// A reserved word is no keyword where it is a part of a name.
#[test]
fn reserved_words_in_names() {
    for name in [
        "∂end", "∇end", "v!end", "a!!end", "∂for!", "end′", "if∇x", "end!", "∂!end",
    ] {
        let src = format!("f(x) = 1\nmutable struct R\n  a::Int\n  {name}::Int\nend\n{name}(x) = 1\ng(x) = {name}\nh(x) = 1");
        assert_eq!(
            names(&syms(&src)),
            ["f", "R", "a", name, name, "g", "h"],
            "{src}"
        );
    }
    // These end.
    for src in [
        "struct R a::Int; end; f(x) = 1",
        "function R(x) a = b' end; f(x) = 1",
        "struct R\n a # !\nend\nf(x) = 1",
    ] {
        assert_eq!(syms(src).last().unwrap().0, "f", "{src}");
    }
    assert_eq!(list("f(x) = if!x\ng(x) = 1"), "f:f/function f:g/function");
}

/// `type` and `immutable` are names since Julia 0.6.
#[test]
fn type_is_a_name() {
    let s = syms("module M\nfunction f(type)\n  type end\ng(x) = 1\nend\nh(x) = 1");
    assert_eq!(names(&s), ["M", "f", "g", "h"]);
    // `typegroup` opens a block after a macro too.
    let s = syms("module M\n@eval typegroup\nstruct D end\nend\nf(x) = 1\nend");
    assert_eq!(names(&s), ["M", "D", "f"]);
    assert!(s[0].3.ends_with("f(x) = 1\nend"));
    let s = syms("module M\ntypegroup mutable struct D end end\nf(x) = 1\nend");
    assert!(
        names(&s) == ["M", "D", "f"] && s[0].3.ends_with("f(x) = 1\nend"),
        "{s:?}"
    );
    for line in [
        "type isa DataType && return 1",
        "type in (1, 2) || throw(1)",
        "type = 1",
        "type.x = 1",
        "type(x)",
        "type, b = 1, 2",
        "type == x",
        "type ? a : b",
        "type |> f",
        "type",
        "type::Int = 3",
        "type[1] = 2",
        "type ∈ x",
        "type => 1",
        "type += 1",
        "type' * 2",
        "type \\ 2",
        "type{T}",
        "type; a",
        "type # c",
        "type isa\n  DataType",
        "type in\n  (1, 2)",
        "type A => B",
        "type A = 1",
        "type A.b c",
        "type where T",
        "type {\n1}",
        "type A{\nT}",
        "abstract\ntype isa Int",
        "primitive\ntype = 2",
        "abstract = 1",
        "typegroup = 1",
        "x = typegroup\n\"d\"",
    ] {
        for word in ["type", "immutable"] {
            let line = line.replace("type ", &format!("{word} "));
            let src = format!("module Big\nfunction check(type)\n  {line}\nend\n{line}\nconst AFTER = 1\nend\nlast(x) = 1");
            let s = syms(&src);
            assert_eq!(names(&s), ["Big", "check", "AFTER", "last"], "{src}");
            assert!(
                s[0].3.ends_with("AFTER = 1\nend") && s[1].3.ends_with(&format!("{line}\nend")),
                "{src}"
            );
        }
    }
}

#[test]
fn globals_and_main() {
    for (src, want) in [
        ("let\n  global f(x) = 1\n  global function g(x) 1 end\n  global function h end\n  global a, b\n  global c = 1\n  global d\n  global @inline function m(x) end\n  global @inline n(x) = 1\n  global @a\n  function o end\nend\nglobal i(x)::T = 1\nglobal j(x)\nk(x) = 1", "f:f/function f:g/function f:h/function f:m/function f:n/function f:o/function f:i/function f:k/function"),
        ("function @main(args)\n  1\nend\n@main(args) = 1\nfunction (@main)(args) end\n(@main)(args) = 1\n@main(args)\n@main\nfunction @foo(x) end\nf(x) = 1", "f:main/function f:main/function f:main/function f:main/function f:f/function"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

/// Declarations are found in every block that may hold them at the top
/// level, in a module or not.
#[test]
fn top_level_blocks() {
    let decls = "f(x) = 1\nfunction g(x) end\nstruct S\n  a\nend\nconst c = 1\nmacro m() end\nabstract type T end\n";
    let want = "f:f/function f:g/function S/struct a/field c/const f:m/macro T/abstract_type";
    for (head, tail) in [
        ("", ""),
        ("if x\n", "end"),
        ("if x\n a\nelseif y\n", "end"),
        ("if x\n a\nelse\n", "end"),
        ("@static if x\n", "end"),
        ("begin\n", "end"),
        ("@eval begin\n", "end"),
        ("let x = 1\n", "end"),
        ("for i in 1:3\n", "end"),
        ("while x\n", "end"),
        ("try\n", "catch\nend"),
        ("try\n a\ncatch e\n", "end"),
        ("@testset \"x\" begin\n", "end"),
        ("@testset \"x $(1)\" verbose = true begin\n", "end"),
        ("@testset \"x\" for i in 1:3\n", "end"),
        ("Test.@testset Foo \"x\" begin\n", "end"),
        ("@timeit to \"x\" begin\n", "end"),
    ] {
        assert_eq!(list(&format!("{head}{decls}{tail}\n")), want, "{head}");
        let m = format!("module M\n{head}{decls}{tail}\nend\nz(x) = 1");
        assert_eq!(list(&m), format!("M/module {want} f:z/function"), "{head}");
    }
    assert_eq!(
        list("@show f(x) do y\n g(x) = 1\nend\n@foo x = begin\n g(x) = 1\nend"),
        ""
    );
    assert_eq!(
        list("module A; f(x) = 1; end\nmodule B module C end end"),
        "A/module f:f/function B/module"
    );
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}const a = \"né\"\r\nstruct Bü # é\r\n\u{a0}ñ::Int\u{3000}\r\n    c\u{85}\r\nend\r\nf(x)\u{a0}= 'é'\r\nfunction 名()\r\n  1\r\nend\r\ng(x) = 1\r";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "Bü", "ñ", "c", "f", "名", "g"]);
    assert_eq!(find(&s, "ñ").3, "ñ::Int");
    assert_eq!(find(&s, "f").3, "f(x)\u{a0}= 'é'");
    assert_eq!(find(&s, "名").3, "function 名()\r\n  1\r\nend");
    assert!(!syms("\u{feff}f() = x")[0].3.starts_with('\u{feff}'));
}

/// Blocks nested ever deeper: no recursion.
#[test]
fn deep_nesting_is_bounded() {
    for (open, close) in [
        ("module A\n", "\nend"),
        ("if x\n", "\nend"),
        ("(", ")"),
        ("a[", "]"),
        ("function f(x)\n", "\nend"),
        ("struct S\n", "\nend"),
    ] {
        let src = format!(
            "{}{}\ng(x) = 1",
            open.repeat(100_000),
            close.repeat(100_000)
        );
        let h = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                JuliaExtractor
                    .extract(&src)
                    .symbols
                    .last()
                    .map(|s| s.name.clone())
            })
            .unwrap();
        assert_eq!(h.join().unwrap().as_deref(), Some("g"), "{open}");
    }
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("", "@variables ", "x(t) = 1"),
    ("", "@variables x(t) = 1,\n", ""),
    ("", "@variables begin\n", "x(t) = 1"),
    ("", "@a T @variables ", ""),
    ("", "global @a ", "@b(1)"),
    ("", "global @a\n", "@b(1)\n"),
    ("", "@a\n", "@a(x)\n"),
    ("", "@a + begin ", ""),
    ("", "@a + try ", ""),
    ("", "@a :b ", "f(x) = 1"),
    ("", "@a :b begin ", ""),
    ("const a = a", "!", "\nb = 1"),
    ("a", "!end", ""),
    ("", "type A{", ""),
    ("", "(begin\ntype A{ )\n", ""),
    ("", "global f(x)::T ", ""),
    ("", "f(x)::\n", "=#"),
    ("a = ", "+", "\nb"),
    ("", "\n@m !", ""),
    ("", "a = +\n", ""),
    ("", "@a :b @c ", "@d(x)"),
    ("const ", "a{T}, ", ""),
    ("", "\"", ""),
    ("", "\"\\\"", ""),
    ("\"", "\\\"", ""),
    ("", "\"\"\"", ""),
    ("", "\"\"\" ", ""),
    ("", "a\"", ""),
    ("", "\"$(", ""),
    ("", "\"$(\"", ""),
    ("", "\"$(a) ", ""),
    ("\"", "$(", ""),
    ("\"", "$(a)", "\""),
    ("\"", "$", ""),
    ("", "\"$(a'", ""),
    ("", "\"$(#=", ""),
    ("", "\"$(`$(", ""),
    ("", "\"\"\"$(", ""),
    ("", "`", ""),
    ("", "```", ""),
    ("", "'", ""),
    ("", "\\'", ""),
    ("", "'\\", ""),
    ("", "a'", ""),
    ("", "=", ""),
    ("", "#=", ""),
    ("", "#= =#", ""),
    ("", "#", ""),
    ("", "#\n", ""),
    ("", "0.", ""),
    ("", "1e+", ""),
    ("", "1_", ""),
    ("", "\\", ""),
    ("", "(", ""),
    ("", ")", ""),
    ("", "(", ")"),
    ("", "[(", ""),
    ("", "a[", ""),
    ("", "a[end", ""),
    ("", "end ", ""),
    ("", "end\n", ""),
    ("(", "end ", ")"),
    ("", "begin ", ""),
    ("", "begin\n", ""),
    ("", "if ", ""),
    ("", "[x for ", ""),
    ("", "[x for y in z] ", ""),
    ("", "do ", ""),
    ("", "function ", ""),
    ("", "function\n", ""),
    ("", "function f", ""),
    ("", "function f\n", ""),
    ("", "function f(", ""),
    ("", "function f(x)\n", ""),
    ("", "function (", ""),
    ("function ", "a.", ""),
    ("", "a.", ""),
    ("", "a.b(", ""),
    ("", "a.\n", ""),
    ("", "f(x) = ", ""),
    ("", "f(x) = \n", ""),
    ("", "f(x)::a,\n", ""),
    ("", "f(x)::a ", ""),
    ("", "f(x) where\n", ""),
    ("", "f(x) where a\n", ""),
    ("", "f(x)::a;", ""),
    ("", "f(x) = 1;", ""),
    ("", "f(x) = 1 +\n", ""),
    ("", "f(", ""),
    ("", "f(x)", ""),
    ("", "f(x)\n", ""),
    ("", "+", ""),
    ("", "+\n", ""),
    ("", "+(", ""),
    ("", "!", ""),
    ("a", "!", ""),
    ("", "∇", ""),
    ("", "∘", ""),
    ("", "struct ", ""),
    ("", "struct A\n", ""),
    ("struct A\n", "a\n", "end"),
    ("struct A\n", "a::B,\n", "end"),
    ("struct A\n", "a::B;", "end"),
    ("struct A <:\n", "B,\n", "end"),
    ("", "module ", ""),
    ("", "module A\n", ""),
    ("", "abstract type ", ""),
    ("", "type A\n", ""),
    ("", "const ", ""),
    ("", "const a, ", ""),
    ("", "const a = ", ""),
    ("", "const a::", ""),
    ("", "const a::b,\n", ""),
    ("const ", "a, ", ""),
    ("const ", "a, ", "= 1"),
    ("", "@", ""),
    ("", "@a ", ""),
    ("", "@a\n", ""),
    ("", "@a(", ""),
    ("", "@a \"\" ", ""),
    ("", "@a b, ", ""),
    ("", "@a b;", ""),
    ("", "@a.b", ""),
    ("", "@enum ", ""),
    ("", "@enum A ", ""),
    ("", "@enum(", ""),
    ("", "@enum A begin ", ""),
    ("@enum A ", "a ", ""),
    ("@enum A ", "a=", ""),
    ("@enum A ", "a,\n", ""),
    ("", ":", ""),
    ("", ":end ", ""),
    ("", "quote ", ""),
    ("", ";", ""),
    ("", "\u{e9}", ""),
    ("", "\u{a0}", ""),
    ("", "\u{feff}", ""),
];

/// Pieces that open, continue or close a form, for [`pairs_timing`].
const PIECES: &[&str] = &[
    "@variables ",
    "\"",
    "\"\"\"",
    "\\\"",
    "\"$(",
    "$(",
    "a\"",
    "`",
    "'",
    "a'",
    "\\",
    "#=",
    "=#",
    "#",
    "\n",
    "\r\n",
    "(",
    ")",
    "[",
    "a[",
    "]",
    "{",
    "}",
    ";",
    ", ",
    " = ",
    "::",
    " where ",
    "end ",
    "begin ",
    "\nif ",
    " for ",
    " do ",
    "\nfunction ",
    "\nfunction f(x) ",
    "\nf(x) = ",
    "\nf(x)::",
    "\nstruct S\n",
    " a::",
    "\nmodule M\n",
    "\nconst a",
    "\n@m ",
    "\n@enum E ",
    "\n@enum E begin ",
    ":",
    "a.",
    "+",
    "+\n",
    "!",
    "∇",
    "∘",
    "quote ",
    "@a",
    "@a ",
    "@a(x)",
    "@a(x) ",
    "@a :b ",
    "@a T ",
    "a",
    "a ",
    "f(x) ",
    "f(x) = 1",
    "a,",
    "a{T}",
    "const a{T} ",
    "type A{",
    "type A{T} <: ",
    "type isa ",
    "global f(x) ",
    "∂end",
    "v!end",
    "try ",
    "+ ",
    "@main(x) ",
    "\"d\" ",
];

/// What a run of pieces may stand in.
const HEADS: &[&str] = &[
    "",
    "struct S\n",
    "module M\n",
    "const a",
    "@enum E begin\n",
    "@a ",
    "f(x) = ",
    "function f(",
];

const HEADS_OF_RUNS: (&str, &str) = ("const a = a", "\nb = 1");

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        JuliaExtractor.extract(&src);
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
    let scanners: &[Extract] = &[|s| JuliaExtractor.extract(s)];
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
                .spawn(move || JuliaExtractor.extract(&src).tokens.len())
                .unwrap();
            assert!(h.join().is_ok(), "{p:?}");
        }
    }
}

#[test]
fn metadata() {
    assert_eq!(JuliaExtractor.language(), "julia");
    assert_eq!(JuliaExtractor.extensions(), ["jl"]);
    assert!(JuliaExtractor
        .version()
        .starts_with("julia-scan-1+deep1+tok"));
}

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &JuliaExtractor.extract(src));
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
        check(&src, &JuliaExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(function f\\(x\\)|function |function g end|macro m\\(\\)|f\\(x\\) = |f\\(x::T\\)::T where \\{T\\} = |Base\\.:\\+\\(a, b\\) = |Base\\.show\\(|\\(f::Foo\\)\\(x\\) = |struct S|mutable struct |abstract type A end|primitive type |module M|baremodule |quote |begin |let |let x = 1|if x|elseif y|else|for i in 1:n|while |try|catch e|finally| do y|end|end|end|end|return |const c = |const a, b|const a::Int |const a\\{T\\} = |const ≅ = |@main\\(x\\) = |function @main\\(x\\) |@a |@a :b |@a T |@variables |M\\.@variables begin\n|x\\(t\\) = 1 |@a\\(x\\)\n|global f\\(x\\) = |global function f|type A\n|type A\\{T\\} <: B |type isa |\ntype in |immutable |typegroup |∂end|v!end|∇|end′|!|f\\(x\\)::Int |global |@inline |Base\\.@kwdef |@enum E |@enum E begin|@doc \"d\" |@t\\(x\\) |a\\[|a\\[end|begin:end|\\[x for |\\(x if | for x in y|x' |'a'|'|\"\\$\\(|\\$\\(|\"s\\\\\"\"|\"|\"\"\"|r\"\\\\\"|`|:end|:\\(|:|x\\.end|::Int|name|a::T|v!|∇|∘|\\+|=|=>|==|,|;|\\(|\\(|\\)|\\)|\\]|\\{|\\}|#=|=#|# c|2x|1\\.5e-3|é|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n|\n|\n| | | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &JuliaExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..6000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &JuliaExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..6000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &JuliaExtractor.extract(&src));
        check(&SHAPES[..a], &JuliaExtractor.extract(&SHAPES[..a]));
    }
}

/// At most `MAX_DEPTH` symbols nest, and what follows a deeper nest is found, in
/// the right declaration (#463).
#[test]
fn symbols_nest_to_a_limit() {
    for (open, close) in [("module a\n", "\nend\n"), ("struct a\n", "\nend\n")] {
        for n in [MAX_DEPTH - 2, MAX_DEPTH - 1, MAX_DEPTH, 3 * MAX_DEPTH] {
            let src = format!(
                "module outer\n{}{}\nw(x) = 1\nend\nz(x) = 2\n",
                open.repeat(n),
                close.repeat(n)
            );
            let s = syms(&src);
            let count = |name: &str| s.iter().filter(|x| x.0 == name).count();
            assert_eq!(count("a"), n.min(MAX_DEPTH - 1), "{open:?} {n}");
            let text = |name: &str| &s.iter().find(|x| x.0 == name).expect(name).3;
            assert!(text("outer").contains(text("w").as_str()), "{open:?} {n}");
            assert!(!text("outer").contains(text("z").as_str()), "{open:?} {n}");
        }
    }
}
