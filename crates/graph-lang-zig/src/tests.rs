use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.zig");

fn run(src: &str) -> Extraction {
    let out = ZigExtractor.extract(src);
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
        assert!(d <= 2 * MAX_DEPTH + 2, "{s:?} at depth {d}");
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
    use SymbolKind::*;
    let s = syms(SHAPES);
    assert_eq!(
        triples(&s),
        [
            ("std", Constant, "const"),
            ("Allocator", Constant, "const"),
            ("max_sides", Constant, "const"),
            ("counter", Variable, "var"),
            ("scratch", Variable, "var"),
            ("name", Variable, "field"),
            ("sides", Variable, "field"),
            ("Point", Type, "struct"),
            ("x", Variable, "field"),
            ("y", Variable, "field"),
            ("origin", Constant, "const"),
            ("init", Method, "function"),
            ("distance", Method, "function"),
            ("Color", Type, "enum"),
            ("red", Constant, "enum_member"),
            ("green", Constant, "enum_member"),
            ("dark blue", Constant, "enum_member"),
            ("isWarm", Method, "function"),
            ("Shape", Type, "union"),
            ("circle", Variable, "field"),
            ("radius", Variable, "field"),
            ("rect", Variable, "field"),
            ("none", Variable, "field"),
            ("Self", Constant, "const"),
            ("area", Method, "function"),
            ("DrawError", Type, "error_set"),
            ("Empty", Constant, "error"),
            ("not ready", Constant, "error"),
            ("Handle", Type, "opaque"),
            ("handle_close", Method, "function"),
            ("Header", Type, "struct"),
            ("magic", Variable, "field"),
            ("flags", Variable, "field"),
            ("a", Variable, "field"),
            ("rest", Variable, "field"),
            ("List", Function, "function"),
            ("List", Type, "struct"),
            ("items", Variable, "field"),
            ("allocator", Variable, "field"),
            ("Self", Constant, "const"),
            ("Node", Type, "struct"),
            ("value", Variable, "field"),
            ("next", Variable, "field"),
            ("push", Method, "function"),
            ("impl", Type, "struct"),
            ("now", Method, "function"),
            ("now", Method, "function"),
            ("write", Function, "function"),
            ("entry", Function, "function"),
            ("usage", Constant, "const"),
            ("parse", Function, "function"),
            ("distance is \\\"zero\\\"", Function, "test"),
            ("parse", Function, "test"),
        ]
    );
    let kinds: std::collections::HashSet<&str> = s.iter().map(|x| x.2.as_str()).collect();
    assert_eq!(kinds.len(), LANG_KINDS.len());
    assert_eq!(find(&s, "sides").3, "sides: u32 = 4");
    assert_eq!(find(&s, "counter").3, "pub var counter: usize = 0;");
    assert_eq!(find(&s, "y").3, "y: f32 = 1.5e-3");
    assert_eq!(find(&s, "green").3, "green = 2");
    assert_eq!(find(&s, "dark blue").3, "@\"dark blue\"");
    assert!(find(&s, "distance").3.starts_with("pub inline fn"));
    assert!(
        find(&s, "Point").3.starts_with("pub const Point") && find(&s, "Point").3.ends_with("};")
    );
    let list = s.iter().filter(|x| x.0 == "List").collect::<Vec<_>>();
    assert!(list[0].3.starts_with("pub fn List") && list[0].3.ends_with('}'));
    assert!(list[1].3.starts_with("struct {") && list[1].3.ends_with('}'));
    assert_eq!(
        find(&s, "write").3,
        "extern \"c\" fn write(fd: c_int, buf: [*]const u8, len: usize) isize;"
    );
}

#[test]
fn lexical_forms() {
    let lits = |src: &str| of_class(src, TokenClass::Literal);
    assert_eq!(
        lits(r#"a = "x\"y{"; b = '"'; c = '\''; d = '\\'; e = '\u{1F600}'; f = 'é';"#),
        [
            r#""x\"y{""#,
            "'\"'",
            r"'\''",
            r"'\\'",
            r"'\u{1F600}'",
            "'é'"
        ]
    );
    // One token per line of a multi-line string, `//` and quotes inside.
    assert_eq!(
        lits("const a =\n    \\\\x \"y' // z\r\n    \\\\\n;"),
        ["\\\\x \"y' // z", "\\\\"]
    );
    // Comments: no block comments, the line end is not part of one.
    assert_eq!(
        of_class(
            "//! a\r\n/// b's\n// \"\nx /* y */ z // é",
            TokenClass::Comment
        ),
        ["//! a", "/// b's", "// \"", "// é"]
    );
    assert_eq!(texts("a /* b */"), ["a", "/", "*", "b", "*", "/"]);
    assert_eq!(texts("a // b"), ["a", "// b"]);
    // Quoted names, builtins.
    assert_eq!(
        of_class("@\"a b\" @import(x) @\"\\\"\"", TokenClass::Identifier),
        ["@\"a b\"", "import", "x", "@\"\\\"\""]
    );
    // Numbers end before a range and hold their exponent.
    assert_eq!(
        texts("a[0..len] 1.5e-3 0x1.8p+4 0xAp-1 0b1_0 1.. 2.x x.0 1e5 0xe+1 a1 1-2"),
        [
            "a", "[", "0", ".", ".", "len", "]", "1.5e-3", "0x1.8p+4", "0xAp-1", "0b1_0", "1", ".",
            ".", "2", ".", "x", "x", ".", "0", "1e5", "0xe", "+", "1", "a1", "1", "-", "2"
        ]
    );
    assert_eq!(
        texts("1.2.3 0x1.f 0x1.g 5"),
        ["1.2", ".", "3", "0x1.f", "0x1", ".", "g", "5"]
    );
    // A backquote is one token, and no error.
    assert_eq!(texts("` a ` b"), ["`", "a", "`", "b"]);
    // Keywords, but not after a dot.
    assert_eq!(
        of_class("const a = .error; try b.async", TokenClass::Keyword),
        ["const", "try"]
    );
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "const a = \"open;\nfn f() void {}",
        "const a = 'open;\nfn f() void {}",
        "const @\"open = 1;\nfn f() void {}",
        "const a = \"x\\",
        "const a = \"x\\\n\";",
        "\"",
        "'\r\n",
    ] {
        assert!(errors(src), "{src}");
    }
    assert_eq!(texts("\"ab\r\nc"), ["\"ab", "c"]);
    for src in ["", "\u{feff}", "//", "\\\\", "''", "a\\b", "@", "`"] {
        assert!(!errors(src), "{src}");
    }
}

/// Broken brackets cost the declaration they are in, not the file.
#[test]
fn unbalanced_brackets_resynchronize() {
    for (src, want) in [
        (
            "fn a() void {\n    if (x) {\n}\nfn b() void {}\nconst c = 1;",
            "f:a/function f:b/function c/const",
        ),
        ("fn a(\nfn b() void {}", "f:a/function f:b/function"),
        ("}}\n)\nfn a() void {}\n]\nconst b = 1;", "f:a/function b/const"),
        ("const a = (1;\nconst b = 2;", "a/const b/const"),
        ("const a = 1\nconst b = 2;\nvar c: u8 = 1\npub fn d() void {}", "a/const b/const c/var f:d/function"),
        ("const a = 1\ntest \"b\" {}\nvar c = 1\nexport fn d() void {}\nconst e = 2\nthreadlocal var f = 1;", "a/const f:b/test c/var f:d/function e/const f/var"),
        ("fn a() void\nfn b() void {}", "f:a/function f:b/function"),
        ("fn a() void\npub usingnamespace b;\nfn c() void {}", "f:a/function f:c/function"),
        ("a: u32\nfn b() void {}", "a/field f:b/function"),
        ("comptime {\n(\nfn b() void {}", "f:b/function"),
        ("test \"a\" {\nfn b() void {}", "f:a/test f:b/function"),
        ("const A = struct {\n    a: u32,\n    fn b() void {}\n", "A/struct a/field m:b/function"),
        ("fn a() void {} }\nconst b = struct { c: (u8 };\nconst d = 1;", "f:a/function b/struct c/field d/const"),
        ("fn a", "f:a/function"),
        ("fn a()", "f:a/function"),
        ("fn a() [", "f:a/function"),
        ("fn a() }\nfn b() void {}", "f:a/function f:b/function"),
        ("fn a() switch (x) {\nfn b() void {}", "f:a/function f:b/function"),
        ("const a", "a/const"),
        ("const a = ", "a/const"),
        ("const", ""),
        ("fn", ""),
        ("pub", ""),
        ("test", ""),
        ("test \"a\"", ""),
        ("extern", ""),
        ("struct", ""),
        ("const a = struct", "a/const"),
        ("const a = struct(", "a/const"),
        ("const a = struct(b)", "a/const"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

#[test]
fn functions() {
    for (src, want) in [
        // Modifiers and the return type's braces.
        ("pub noinline fn a(b: fn (u8) void) error{ A, B }!void { x(); }\nconst z = 1;", "f:a/function z/const"),
        ("fn a() struct { x: u8, y: u8 } { return .{}; }\nconst z = 1;", "f:a/function z/const"),
        ("fn a() packed struct(u8) { x: u8 } { return .{}; }\nconst z = 1;", "f:a/function z/const"),
        ("fn a(x: anytype) switch (@TypeOf(x)) { u8 => u8, else => u16 } { const q = 1; }\nconst z = 1;", "f:a/function z/const"),
        ("fn a() blk: { const q = u8; break :blk q; } { const r = 1; }\nconst z = 1;", "f:a/function z/const"),
        ("fn a() align(4) linksection(\".x\") callconv(.{ .x86 = .{} }) void { const q = 1; }\nconst z = 1;", "f:a/function z/const"),
        ("fn a() [4]u8 { const q = 1; }\nconst z = 1;", "f:a/function z/const"),
        ("fn @\"a b\"() void {}", "f:a b/function"),
        // Prototypes.
        ("extern fn a(...) void;\nextern \"c\" fn b() c_int;\npub extern var c: c_int;", "f:a/function f:b/function c/var"),
        ("const S = opaque { extern fn a() void; pub fn b() void {} };", "S/opaque m:a/function m:b/function"),
        // Locals are not symbols.
        ("fn a() void { const S = struct { x: u8, fn b() void {} }; _ = S; }", "f:a/function"),
        ("test \"t\" { const S = struct { x: u8 }; }", "f:t/test"),
        // Function types and values.
        ("const F = *const fn (a: u32) void;\nconst G = fn (u8) u8;", "F/const G/const"),
        // A signature over several lines, at the declaration's column.
        ("pub fn a(\n    x: u8,\n)\nvoid\n{\n}\nconst b = 1;", "f:a/function b/const"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

/// A function returning `type`: the container it returns is a type of its
/// name, in whatever branch it stands.
#[test]
fn functions_returning_a_type() {
    for (src, want) in [
        ("fn A(T: type) type { return struct { a: T, fn b() void {} }; }", "f:A/function A/struct a/field m:b/function"),
        ("fn A() type { return packed struct(u8) { a: u8 }; }", "f:A/function A/struct a/field"),
        ("fn A() type { return enum { a, b }; }", "f:A/function A/enum a/enum_member b/enum_member"),
        ("fn A() type { return union(enum) { a, b: u8 }; }", "f:A/function A/union a/field b/field"),
        ("fn A() type { return opaque {}; }", "f:A/function A/opaque"),
        ("fn A(c: bool) type { return if (c) struct { a: u8 } else struct { b: u8 }; }", "f:A/function A/struct a/field A/struct b/field"),
        ("fn A(c: u8) type { switch (c) { 1 => return struct { a: u8 }, else => return struct { b: u8 } } }", "f:A/function A/struct a/field A/struct b/field"),
        ("fn A(c: u8) type { return switch (c) { 1 => struct { a: u8 }, else => u8 }; }", "f:A/function A/struct a/field"),
        ("fn A() callconv(.Inline) type { return struct { a: u8 }; }", "f:A/function A/struct a/field"),
        ("fn A() !type { return struct { a: u8 }; }", "f:A/function A/struct a/field"),
        // A local type, returned by name; other locals are not symbols.
        ("fn A() type { const n = 1; var m = 2; const B = struct { const C = 1; }; return B; }", "f:A/function B/struct C/const"),
        ("fn A() type { const x: []const u8 = \"\"; _ = x; return struct { a: u8 }; }", "f:A/function A/struct a/field"),
        ("fn A() type { comptime const B = enum { a }; { const C = union { b: u8 }; } return B; }", "f:A/function B/enum a/enum_member C/union b/field"),
        // An argument is not what is returned; nor is a value of a container.
        ("fn A() type { return Other(struct { a: u8 }); }", "f:A/function a/field"),
        ("fn A() type { return f(u8, struct { a: u8 }, u8); }", "f:A/function a/field"),
        ("fn A() type { return struct { const B = u8; }.B; }", "f:A/function B/const"),
        ("fn A() type { x(struct { a: u8 }); return u8; }", "f:A/function a/field"),
        ("fn A() type { return u8; }\nfn B() type { return A(); }", "f:A/function f:B/function"),
        // Nested generic types.
        ("fn A() type { return struct { pub fn B() type { return struct { a: u8 }; } }; }", "f:A/function A/struct m:B/function B/struct a/field"),
        // Not `type`.
        ("fn A() Type { return struct { a: u8 }; }", "f:A/function"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    let s = syms("fn A() type { return extern struct { a: u8 }; }");
    assert_eq!(s[1].3, "extern struct { a: u8 }");
}

#[test]
fn constants_and_types() {
    for (src, want) in [
        (
            "const A = extern union { a: u8, b: f32 };",
            "A/union a/field b/field",
        ),
        ("pub const A: type = struct { a: u8 };", "A/struct a/field"),
        ("const A = comptime struct { a: u8 };", "A/struct a/field"),
        (
            "const E = error{};\nconst F = error { A, B, };",
            "E/error_set F/error_set A/error B/error",
        ),
        (
            "const E = A.Error || error{X};\nconst F = A || B;\nconst G = error{Y} || error{Z};",
            "E/error_set X/error F/error_set G/error_set Y/error Z/error",
        ),
        ("const a = b | c;\nconst d = e or f;", "a/const d/const"),
        (
            "const A = if (x) struct { a: u8 } else struct { b: u8 };",
            "A/struct a/field b/field",
        ),
        (
            "const A = if (x) |y| struct { a: u8 } else null;",
            "A/struct a/field",
        ),
        (
            "const A = if (x) null else struct { a: u8 };",
            "A/struct a/field",
        ),
        (
            "const A = switch (x) { .a, .b => extern struct { a: u8 }, else => void };",
            "A/struct a/field",
        ),
        (
            "const A = blk: { const B = struct { b: u8 }; break :blk struct { a: u8 }; };",
            "A/struct B/struct b/field a/field",
        ),
        ("const a = blk: { const b = 1; break :blk b; };", "a/const"),
        (
            "const a = if (f(struct { x: u8 })) 1 else 2;",
            "a/const x/field",
        ),
        (
            "const a = switch (b) { 1 => f(struct { x: u8 }), else => 2 };",
            "a/const x/field",
        ),
        // Values made from a container.
        ("const a = struct { x: u8 }{ .x = 1 };", "a/const x/field"),
        (
            "const a = struct { fn f() void {} }.f;",
            "a/const m:f/function",
        ),
        (
            "const a = if (b) struct { x: u8 }{ .x = 1 } else null;",
            "a/const x/field",
        ),
        (
            "const a = sort(u8, struct { fn less() bool {} }.less);",
            "a/const m:less/function",
        ),
        (
            "const a: struct { x: u8 } = .{ .x = 1 };",
            "a/const x/field",
        ),
        ("const p = *opaque {};", "p/const"),
        (
            "const a = .{ .@\"struct\" = 1, .b = c.@\"error\" };",
            "a/const",
        ),
        (
            "const a align(4) linksection(\"x\") = 1;\nvar b: [2]u8 align(1) = undefined;",
            "a/const b/var",
        ),
        (
            "var a = struct { x: u8 }{ .x = 1 };\nvar T = struct { y: u8 };",
            "a/var x/field T/struct y/field",
        ),
        ("const a = b == c;\nconst d = e <= f;", "a/const d/const"),
        ("const a = 1; const b = 2;", "a/const b/const"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
}

#[test]
fn members() {
    for (src, want) in [
        // Fields: comptime, default values, containers, tuples.
        ("const A = struct { comptime a: u8 = 1, b: []const u8 = \"x,y\", c: ?*const fn (u8, u8) void = null, };", "A/struct a/field b/field c/field"),
        ("const A = struct { u32, []const u8, *const A, B, fn (u8) void, };", "A/struct"),
        ("const A = struct { u32, const B = 1; };", "A/struct B/const"),
        ("const A = struct { a: struct { b: enum { c, d } }, e: u8 };", "A/struct a/field b/field c/enum_member d/enum_member e/field"),
        ("const A = struct { a: error{X}!u8, b: B(.{ .c = 1 }) };", "A/struct a/field X/error b/field"),
        // Enum and union members.
        ("const A = enum(c_int) { a = -1, b = 1 << 2, @\"c d\", _, pub const e = 1; };", "A/enum a/enum_member b/enum_member c d/enum_member e/const"),
        ("const A = union(B) { a: u8, b, c: void align(4), fn d() void {} };", "A/union a/field b/field c/field m:d/function"),
        ("const A = union(enum(u8)) { a: u8 = 1, b };", "A/union a/field b/field"),
        // Other members.
        ("const A = struct { pub usingnamespace B; comptime { _ = 1; } a: u8, test { x(); } test \"t\" {} };", "A/struct a/field f:t/test"),
        ("const A = struct { pub usingnamespace if (x) struct { pub fn f() void {} } else struct {}; b: u8 };", "A/struct b/field"),
        ("const A = struct { threadlocal var a: u8 = 1; pub const B = enum { x }; };", "A/struct a/var B/enum x/enum_member"),
        ("test a {}\ntest @\"b c\" {}\ntest {}\ntest \"\" {}", "f:a/test f:b c/test"),
        ("const x = 1; // const y = 2;\n/// const z = 3;\nconst w = 4;", "x/const w/const"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    // Spans: a field ends before its comma, a declaration after its `;`.
    let s = syms("const A = struct {\n    /// doc\n    a: u8 = f(1, 2), // c\n    b: u8,\n};");
    assert_eq!(find(&s, "a").3, "a: u8 = f(1, 2)");
    assert_eq!(find(&s, "b").3, "b: u8");
    let s = syms("const E = enum {\n    a,\n    b\n};\npub const x = 1 ;");
    assert_eq!(find(&s, "b").3, "b");
    assert_eq!(find(&s, "x").3, "pub const x = 1 ;");
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}const a = \"né\";\r\nconst B = struct {\r\n\u{a0}@\"ü\": u8,\u{3000}\r\n    fn c() void { // é\r\n    }\r\n};\r\nconst d\u{2028}= '名';\u{85}\r\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "B", "ü", "c", "d"]);
    assert_eq!(find(&s, "ü").3, "@\"ü\": u8");
    assert_eq!(find(&s, "d").3, "const d\u{2028}= '名';");
    assert!(!find(&s, "a").3.starts_with('\u{feff}'));
}

#[test]
fn depth_limit() {
    let nest = |n: usize| {
        format!(
            "{}x: u8{}",
            "const A = struct { ".repeat(n),
            " };".repeat(n)
        )
    };
    assert_eq!(syms(&nest(10)).len(), 11);
    assert_eq!(syms(&nest(MAX_DEPTH - 1)).len(), MAX_DEPTH);
    assert!(syms(&nest(MAX_DEPTH + 40)).len() < MAX_DEPTH + 40);
    let small = |src: String| {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || ZigExtractor.extract(&src).symbols.len())
            .unwrap()
            .join()
            .unwrap()
    };
    let n = small(nest(100_000));
    assert!(n > 0 && n <= 2 * MAX_DEPTH);
    small("const A = blk: { ".repeat(100_000));
    small(format!(
        "{}{}",
        "const A = blk: { const B = blk: { ".repeat(50_000),
        "}; };".repeat(50_000)
    ));
    small("fn A() type { return struct { ".repeat(50_000));
    small("a: struct { ".repeat(100_000));
    small("fn A() type { const B = struct { ".repeat(50_000));
}

fn zon(src: &str) -> String {
    let out = ZonExtractor.extract(src);
    let spans: Vec<Span> = out.symbols.iter().map(|s| s.span).collect();
    nesting(&spans);
    assert_eq!(lex::tokenize(src).0.len(), out.tokens.len());
    out.symbols
        .iter()
        .map(|s| {
            assert_eq!(s.kind, SymbolKind::Variable);
            assert_eq!(s.lang_kind.as_deref(), Some(ZON_LANG_KINDS[0]));
            format!(
                "{}={}",
                s.name,
                &src[s.span.start as usize..s.span.end as usize]
            )
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[test]
fn zon_keys() {
    let src = ".{\n    // c\n    .name = .demo,\n    .version = \"0.1.0\",\n    .dependencies = .{\n        .@\"a-b\" = .{ .url = \"x\", .deep = .{ .er = 1 } },\n    },\n    .paths = .{ \"src\", .{ .no = 1 } },\n}\n";
    assert_eq!(
        zon(src),
        ".{X".replace(".{X", "name=.name = .demo|version=.version = \"0.1.0\"|dependencies=.dependencies = .{\n        .@\"a-b\" = .{ .url = \"x\", .deep = .{ .er = 1 } },\n    }|a-b=.@\"a-b\" = .{ .url = \"x\", .deep = .{ .er = 1 } }|url=.url = \"x\"|deep=.deep = .{ .er = 1 }|paths=.paths = .{ \"src\", .{ .no = 1 } }")
    );
    for src in [
        "",
        "1",
        "\"x\"",
        ".a",
        ".{",
        ".{}",
        ".{ 1, 2 }",
        ".{ .{ .a = 1 } }",
        ".{ .a, .b = }",
        "{ .a = 1 }",
    ] {
        assert_eq!(zon(src), "", "{src}");
    }
    assert_eq!(zon(".{ .a = (1, .b = 2 }"), "");
    assert_eq!(zon(".{ .a = 1 }"), "a=.a = 1");
    assert!(ZonExtractor.extract(".{ .a = \"x\n}").has_errors);
    // Caps: a data file does not flood the index.
    let many = |n: usize, item: &str| format!(".{{ {} }}", item.repeat(n));
    assert_eq!(
        ZonExtractor.extract(&many(6_000, ".a = 1, ")).symbols.len(),
        zon_max()
    );
    let deep = ZonExtractor.extract(&many(3_000, ".a = .{ .b = .{ .c = 1 } }, "));
    assert_eq!(deep.symbols.iter().filter(|s| s.name == "c").count(), 666);
    assert_eq!(deep.symbols.len(), zon_max());
    assert!(ZonExtractor.version().starts_with("zon-scan-1+tok"));
    assert_eq!(
        (ZonExtractor.language(), ZonExtractor.extensions()),
        ("zon", &["zon"][..])
    );
}

fn zon_max() -> usize {
    5_000
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("", "\"", ""),
    ("", "\"\\\"", ""),
    ("", "\\\"", ""),
    ("\"", "\\\"", ""),
    ("", "'", ""),
    ("'", "\\'", ""),
    ("", "@\"", ""),
    ("@\"", "\\\"", ""),
    ("", "@", ""),
    ("", "`", ""),
    ("", "\\", ""),
    ("", "\\\\\n", ""),
    ("", "/", ""),
    ("", "//\n", ""),
    ("", "\r", ""),
    ("", "\"\r\n", ""),
    ("", "0", ""),
    ("", "0.", ""),
    ("", "0x1p+", ""),
    ("", "a.", ""),
    ("", "{", ""),
    ("", "}", ""),
    ("", "(", ""),
    ("", ")", ""),
    ("", "[", ""),
    ("", "{", "}"),
    ("", "pub ", ""),
    ("", "extern \"c\" ", ""),
    ("", "comptime ", ""),
    ("", "comptime {", ""),
    ("", "const ", ""),
    ("", "const a ", ""),
    ("", "const a = ", ""),
    ("", "const a = 1\n", ""),
    ("", "const a = 1;", ""),
    ("", "const a = (", ""),
    ("", "const a = struct {", ""),
    ("", "const a = struct {}{};", ""),
    ("", "const a = blk: {", ""),
    ("", "const a = if (b) ", ""),
    ("", "const a = switch (b) {", ""),
    ("const a = ", "b || ", ""),
    ("const a = ", "extern ", ""),
    ("const a = if (b) ", "extern ", "struct {};"),
    ("const a = if (b) ", "extern x ", ""),
    ("", "struct", ""),
    ("", "struct ", ""),
    ("", "struct(", ""),
    ("", "struct(a)", ""),
    ("", "struct {", ""),
    ("", "error {", ""),
    ("", "error {A} ", ""),
    ("", "enum { a, ", ""),
    ("const a = enum { ", "a, ", "};"),
    ("const a = struct { ", "a: u8, ", "};"),
    ("const a = struct { ", "u8, ", "};"),
    ("", "a: struct {", ""),
    ("", "a: ", ""),
    ("", "a, ", ""),
    ("", "fn ", ""),
    ("", "fn a", ""),
    ("", "fn a\n", ""),
    ("", "fn a(", ""),
    ("", "fn a() ", ""),
    ("", "fn a() void {", ""),
    ("", "fn a() void {\n", ""),
    ("", "fn a() switch {", ""),
    ("", "fn a() struct {", ""),
    ("", "fn a() type { return ", ""),
    ("", "fn a() type { return struct {", ""),
    ("fn a() type { return ", "extern ", "struct {}; }"),
    ("fn a() type { return ", "f(struct {}, ", "}"),
    ("fn a() type { ", "const b = struct {}; ", "}"),
    ("fn a() type { ", "const b = blk: {", "}"),
    ("", "test ", ""),
    ("", "test \"a\" ", ""),
    ("", "test \"a\" {", ""),
    ("", "usingnamespace ", ""),
    ("", "\u{e9}", ""),
    ("", "\u{a0}", ""),
    ("", "\u{feff}", ""),
];

/// Pieces that open, continue or close a form, for [`pairs_timing`].
const PIECES: &[&str] = &[
    "\"",
    "\\\"",
    "'",
    "@\"",
    "\\\\",
    "//",
    "\n",
    "\r\n",
    "`",
    "0x1.",
    "(",
    ")",
    "[",
    "{",
    "}",
    ";",
    ",",
    "=",
    ".",
    "|",
    "||",
    "pub ",
    "extern ",
    "packed ",
    "comptime ",
    "const a = ",
    "const a: ",
    "var b ",
    "fn f(",
    "fn f() ",
    "fn F() type {",
    "return ",
    "struct {",
    "struct(",
    "enum {",
    "union(enum) {",
    "error{",
    "switch ",
    "blk: {",
    "break :blk ",
    "if (x) ",
    "else ",
    "=> ",
    "a: ",
    "a, ",
    "test \"t\" {",
    "\ntest a {",
    "\nconst a = 1",
    "\nfn f() void {",
    "é",
    "a",
    "a.b",
    " a = 1,",
    "const A = B || ",
    ".a = .{",
    ".a = 1, ",
    "pub fn f(a: u8) !u8 {",
    "if (x) struct {",
];

/// What a run of pieces may stand in.
const HEADS: &[&str] = &[
    "",
    "const A = struct {\n",
    "const A = ",
    "fn F(comptime T: type) type {\n",
    "const E = enum {\n",
    ".{\n",
];

const HEADS_OF_RUNS: (&str, &str) = ("const a = a", ";\nconst b = 1;");

/// In a function returning `type`: the first statement is one like the
/// others, and an argument after a call is still an argument.
#[test]
fn statements_and_arguments_of_type_functions() {
    let s = syms("pub fn L1(comptime T: type) type {\n    const Node = struct { next: T };\n    return struct { head: Node };\n}");
    let want = [
        ("L1", "function"),
        ("Node", "struct"),
        ("next", "field"),
        ("L1", "struct"),
        ("head", "field"),
    ];
    assert_eq!(
        s.iter()
            .map(|s| (s.0.as_str(), s.2.as_str()))
            .collect::<Vec<_>>(),
        want
    );
    let s = syms("fn F() type {\n    return Wrap(g(1), struct { a: u8 });\n}");
    assert_eq!(s.iter().filter(|s| s.0 == "F").count(), 1, "{s:?}");
}

/// Containers that are not what a constant or function stands for, and
/// braces that are not the body.
#[test]
fn containers_and_bodies_apart() {
    for (src, want) in [
        // Names since Zig 0.16, and a modifier since then.
        ("pub fn async(x: u8) void {}\nfn await() void {}\nconst async = 1;\nconst E = enum { sync, async };", "f:async/function f:await/function async/const E/enum sync/enum_member async/enum_member"),
        ("const A = bitpack struct(u32) { a: u8 };\nconst B = if (x) bitpack union { b: u8 } else u8;\nfn C() type { return bitpack struct { c: u8 }; }", "A/struct a/field B/union b/field f:C/function C/struct c/field"),
        ("const P = if (a) *struct { x: u8 } else void;", "P/const x/field"),
        ("const n = if (a) @sizeOf(if (b) struct { x: u8 } else u8) else 0;", "n/const x/field"),
        ("fn F() type { var t: struct { a: u8 } = undefined; return struct { b: u8 }; }", "f:F/function a/field F/struct b/field"),
        ("fn F() type { if (x) return u8; _ = opaque {}; return struct { b: u8 }; }", "f:F/function F/struct b/field"),
        ("fn F() type { if (x) {} const A = struct { a: u8 }; return A; }", "f:F/function A/struct a/field"),
    ] {
        assert_eq!(list(src), want, "{src}");
    }
    assert_eq!(
        syms("fn C() type { return bitpack struct { c: u8 }; }")[1].3,
        "bitpack struct { c: u8 }"
    );
    for src in [
        "fn f(x: T) switch (T) { u8 => u8, else => T } { return x; }",
        "fn f() blk: { break :blk u8; } { return 1; }",
        "fn f() error{ A, B }!struct { a: u8 } { return 1; }",
    ] {
        let s = syms(&format!("{src}\nconst a = 1;"));
        assert_eq!(s[0].3, src);
        assert_eq!(s.last().unwrap().0, "a");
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
        ZigExtractor.extract(&src);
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
    let scanners: &[Extract] = &[|s| ZigExtractor.extract(s), |s| ZonExtractor.extract(s)];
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
                .spawn(move || ZigExtractor.extract(&src).tokens.len())
                .unwrap();
            assert!(h.join().is_ok(), "{p:?}");
        }
    }
}

#[test]
fn metadata() {
    assert_eq!(ZigExtractor.language(), "zig");
    assert_eq!(ZigExtractor.extensions(), ["zig"]);
    assert!(ZigExtractor.version().starts_with("zig-scan-1+tok"));
}

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &ZigExtractor.extract(src));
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
        check(&src, &ZigExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(const A = |const a: u8 = |pub |var b = |threadlocal |comptime |extern |extern \"c\" |export |inline |fn f|fn g\\(\\) void |fn H\\(T: type\\) type |\\(a: u8\\)|struct |packed struct\\(u8\\) |enum |enum\\(u8\\) |union\\(enum\\) |opaque |error|error\\{X\\}|\\|\\| |!void |return |if \\(x\\) |else |switch \\(x\\) |=> |blk: |break :blk |test \"t\" |test t |test |usingnamespace B|a: u8|b = 1|@\"q r\"|@import\\(|callconv\\(\\.C\\) |align\\(4\\) |\"s\\\\\"\"|\"|'\"'|'|\\\\\\\\m \"|// c|///|0\\.\\.n|\\.\\{|\\.|\\{|\\{|\\{|\\}|\\}|\\};|\\(|\\)|\\[|\\]|;|;|,|, |=|é|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n|\n| | | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &ZigExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..6000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &ZigExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..6000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &ZigExtractor.extract(&src));
        check(&SHAPES[..a], &ZigExtractor.extract(&SHAPES[..a]));
    }
}
