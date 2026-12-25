use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/Shapes.mm");

fn run(src: &str) -> Extraction {
    let out = ObjcExtractor.extract(src);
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

/// Names of the symbols of `src`, in order.
fn n(src: &str) -> Vec<String> {
    syms(src).into_iter().map(|x| x.0).collect()
}

fn of_class(src: &str, class: TokenClass) -> Vec<String> {
    run(src)
        .tokens
        .iter()
        .filter(|t| t.class == class)
        .map(|t| t.text.clone())
        .collect()
}

fn literals(src: &str) -> Vec<String> {
    of_class(src, TokenClass::Literal)
}

fn comments(src: &str) -> Vec<String> {
    of_class(src, TokenClass::Comment)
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
/// (keywords aside), or the fallback's in a look-alike; symbols in order, nested or disjoint, no token
/// crossing a symbol boundary, lang_kinds from the closed set.
fn check(src: &str, ex: &Extraction) {
    let lc = line_cols(src);
    let (plain, error) = lex::tokenize(src);
    if !sniff::is_objc(src, &plain) {
        assert_eq!(ex.tokens, tokenizer::tokenize(src));
        assert!(ex.symbols.is_empty() && !ex.has_errors);
        return;
    }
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
        let first = t.text.chars().next().unwrap();
        let last = t.text.chars().next_back().unwrap();
        assert!(
            !first.is_whitespace() && !last.is_whitespace(),
            "{t:?} starts or ends with whitespace in {src:?}"
        );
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
        assert!(!s.name.is_empty(), "{s:?} in {src:?}");
        assert_eq!(s.name.trim(), s.name);
        let lk = s.lang_kind.as_deref().unwrap_or_default();
        assert!(LANG_KINDS.contains(&lk), "lang_kind {lk:?} not in the set");
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        assert!(d <= c::MAX_DEPTH + 1, "{s:?} at depth {d}");
        if let Some(owner) = &s.owner {
            assert!(!owner.is_empty() && s.kind == SymbolKind::Method);
        }
    }
}

#[test]
fn fixture() {
    use SymbolKind::*;
    let s = syms(SHAPES);
    assert_eq!(
        triples(&s),
        [
            ("SHAPE_MAX", Other, "macro"),
            ("SQUARE", Other, "macro"),
            ("kShapeName", Constant, "const"),
            ("kInset", Constant, "const"),
            ("counter", Variable, "variable"),
            ("ShapeKind", Type, "enum"),
            ("ShapeKindNone", Constant, "enumerator"),
            ("ShapeKindBox", Constant, "enumerator"),
            ("ShapeBlock", Type, "typedef"),
            ("ShapeSize", Type, "typedef"),
            ("ShapePoint", Type, "struct"),
            ("x", Variable, "field"),
            ("Shape", Type, "protocol"),
            ("area", Method, "method"),
            ("shape:didScale:", Method, "method"),
            ("sides", Variable, "property"),
            ("Box", Type, "interface"),
            ("title", Variable, "property"),
            ("subtitle", Variable, "property"),
            ("onTap", Variable, "property"),
            ("map", Variable, "property"),
            ("open", Variable, "property"),
            ("boxWithSize:", Method, "class_method"),
            ("initWithFrame:style:", Method, "method"),
            ("log:", Method, "method"),
            ("init", Method, "method"),
            ("foo::", Method, "method"),
            ("Box", Type, "extension"),
            ("delegate", Variable, "property"),
            ("Box(Drawing)", Type, "category"),
            ("draw", Method, "method"),
            ("shapes", Module, "namespace"),
            ("Holder", Type, "class"),
            ("Holder", Method, "constructor"),
            ("get", Method, "method"),
            ("value", Variable, "field"),
            ("total", Method, "method"),
            ("Scale", Function, "function"),
            ("Box", Type, "implementation"),
            ("kBoxKey", Constant, "const"),
            ("defaults", Variable, "variable"),
            ("Helper", Function, "function"),
            ("boxWithSize:", Method, "class_method"),
            ("initWithFrame:style:", Method, "method"),
            ("area", Method, "method"),
            ("Box(Drawing)", Type, "implementation"),
            ("draw", Method, "method"),
            ("main", Function, "function"),
        ]
    );
    let body = &s.iter().rfind(|x| x.0 == "initWithFrame:style:").unwrap().3;
    assert!(body.ends_with("return self;\n}"), "{body}");
    assert!(s
        .iter()
        .rfind(|x| x.0 == "area")
        .unwrap()
        .3
        .ends_with(")x\"[0];\n}"));
    let owner = run(SHAPES).symbols.into_iter().find(|s| s.name == "total");
    assert_eq!(owner.unwrap().owner.as_deref(), Some("Outer"));
}

const HEAD: &str = "#import \"A.h\"\n";

/// The names in `src`, after an `#import`.
fn h(src: &str) -> Vec<String> {
    n(&format!("{HEAD}{src}"))
}

/// The names in `src` as the inside of an `@interface`.
fn inside(src: &str) -> Vec<String> {
    let mut v = n(&format!("@interface C : B\n{src}\n@end\n"));
    assert_eq!(v.remove(0), "C");
    v
}

#[test]
fn look_alikes_keep_their_tokens() {
    for src in [
        // MATLAB and Octave.
        "% a comment\nfunction y = f(x)\ny = x';\nend\n",
        "function [a, b] = g(x)\n  a = 'it''s'; b = \"x\";\nend\n",
        "classdef Foo < handle\n  properties\n  end\nend\n",
        "x = 1;\ny = x';\n",
        "x=[1 2\n3];\n",
        "[a, b] = size(x);\n",
        "## Copyright (C)\n## usage: f\nfunction f ()\nendfunction\n",
        "# define the thing\nx = 1\n",
        "# if defined by the user\nx = 1\n",
        "# if x is set\nx = 1\n",
        "# if (x) then\nx = 1\n",
        "# error in f\nx = 1\n",
        "# warning \"x\"\nx = 1\n",
        "# pragma is not a word\nx = 1\n",
        "# undef\nx = 1\n",
        "extern \"x\"\n",
        "#!/usr/bin/env octave\n1;\n# if x\n",
        "#line of text\nx = 1\n",
        "# if A is set\nx = 1\n",
        "# define kFoo 1\nx = 1\n",
        "x = 1\n# if A is set\n",
        "more off\nformat long\n#if (x > 2)\nx = [1 2 3];\nstruct foo { a b }\n",
        "FOO ;test\n S X=1\n #define X 1\n",
        "DISP \"x\"\nx = 1\n",
        "#!/usr/bin/octave\nx = 1\n",
        "1;\nfunction f\nend\n",
        "clear all; close all\n",
        "if nargin < 1\n x = 1;\nend\n",
        "figure(1);\nplot(x, y);\n",
        "addpath('x')\nfoo(a){1}\n",
        "%{\n#import <x.h>\n@interface A\n%}\n",
        "disp hello\nfprintf('%d', 1)\n",
        "obj.x = 1;\n@interface\n",
        // Mathematica, Mercury, Magma, Metamath, FreeMind.
        "(* ::Package:: *)\nBeginPackage[\"X`\"]\n",
        "f[x_] := x^2 /* g\n",
        "Needs[\"X`\"]\n",
        ":- module foo.\n:- interface.\n",
        "$( comment $)\n$c wff $.\n",
        "<map version=\"1.0.1\">\n<node TEXT=\"it's\"/></map>\n",
        "intrinsic F(x) -> RngInt\n",
        "implement Command;\ninclude \"sys.m\";\n",
        "",
        "\n\n",
        "// only a comment\n",
        "/* only */",
    ] {
        let out = run(src);
        assert!(!sniff::is_objc(src, &lex::tokenize(src).0), "{src}");
        assert_eq!(out.tokens, tokenizer::tokenize(src), "{src}");
        assert!(out.symbols.is_empty() && !out.has_errors, "{src}");
    }
}

#[test]
fn objective_c_is_recognized() {
    for src in [
        "#import <A/A.h>\n",
        "#import A\n",
        "# import <A.h>\n",
        "#include \"a.h\"\n",
        "#ifndef X\n#endif\n",
        "#if X\n#endif\n",
        "# define X 1\n",
        "# pragma mark - x\nint x;\n",
        "# pragma once\n",
        "#\tpragma clang diagnostic push\n",
        "# if defined(X)\n# endif\n",
        "# if !defined X && 1\n# endif\n",
        "# if (!defined(X))\n# endif\n",
        "# if __has_include(<A/A.h>)\n# endif\n",
        "# ifndef Foo_h\n# endif\n",
        "extern \"C\" {\nint f(void);\n}\n",
        "extern \"C\" int foo(void);\n",
        "extern \"C++\" { }\n",
        "#line 1 \"x\"\n",
        "# define kFoo 1\n#import <a.h>\n@implementation A\n@end\n",
        "# if x\n# include <a.h>\n# endif\n",
        "# if A\n# endif\n",
        "# if A && b\n# endif\n",
        "MODULE_ID \"x\"\n#import <a.h>\n",
        "void /* c */ f(void) {\n}\n",
        "#!/usr/bin/env runner\n#import <a.h>\n",
        "#!/usr/bin/env runner\nint f(void) { }\n",
        "\u{feff}#!/usr/bin/env runner\n#import <a.h>\n",
        "# warning \"x\"\n#import <a.h>\n",
        "# error \"x\"\n@implementation A\n@end\n",
        "#pragma once\n",
        "\u{feff}// c\n/* d */\n\n#import <A.h>\n",
        "// a \\\n x = 1\n@class A;\n",
        "@import A;\n",
        "@interface A\n@end\n",
        "typedef int A;\n",
        "static int x;\n",
        "void *p;\n",
        "- (void)a { }\n",
        "+ (void)a { }\n",
        "NS_ASSUME_NONNULL_BEGIN\n@interface A\n@end\n",
        "AppDelegate *x;\n#import \"a.h\"\n",
        "FOO(x)\n@implementation A\n@end\n",
        "CGFloat f(CGFloat x) { return x; }\n",
        "NSArray<A *> *f(int (*g)(int)) {}\n",
        "std::string f(int x) {}\n",
        "[[noreturn]] void f() {}\n",
        "/* open",
        "namespace a { }\n",
    ] {
        assert!(sniff::is_objc(src, &lex::tokenize(src).0), "{src}");
    }
}

#[test]
fn strings_comments_and_characters() {
    let l = |s: &str| literals(&format!("{HEAD}{s}"))[1..].to_vec();
    assert_eq!(
        l("@\"a\\\"b\" L\"c\" @\"\""),
        ["\"a\\\"b\"", "\"c\"", "\"\""]
    );
    assert_eq!(l("\"a\\\nb\" \"c\\\r\nd\""), ["\"a\\\nb\"", "\"c\\\r\nd\""]);
    assert_eq!(
        l("'a' '\\'' '\\u{41}' 'TEXT'"),
        ["'a'", "'\\''", "'\\u{41}'", "'TEXT'"]
    );
    assert_eq!(
        l("1'000'000 0xFF'FF 1.5f"),
        ["1'000'000", "0xFF'FF", "1.5f"]
    );
    assert_eq!(
        l("R\"(a\"\n)\" u8R\"x()\")x\" R\"y(\""),
        ["R\"(a\"\n)\"", "u8R\"x()\")x\"", "\"y(\""]
    );
    // A stray quote (prose) is one token, and loses nothing after it.
    assert_eq!(
        h("#error it's \"bad\n#if 0\ndon't\n#endif\nint f() { }"),
        ["f"]
    );
    let c = comments(&format!(
        "{HEAD}// a \\\n b\nx; // c  \n/* d\n * e */ \"//\" // f\\\r\ng"
    ));
    assert_eq!(c, ["// a \\\n b", "// c", "/* d\n * e */", "// f\\\r\ng"]);
}

#[test]
fn an_unterminated_comment_is_an_error() {
    assert!(errors("#import <a.h>\nint f() {}\n/* open"));
    assert!(errors("#import <a.h>\nint f() {}\n/*/"));
    assert!(!errors("#import <a.h>\n// /* x\n\"/*\""));
}

#[test]
fn keywords() {
    let k = |s: &str| of_class(&format!("{HEAD}{s}"), TokenClass::Keyword);
    assert_eq!(
        k("@interface A\n@property int end;\n@end\n@selector(class) x.import; int class;"),
        ["interface", "property", "int", "end", "selector", "int"]
    );
    // The words of C++ in a C++ file only.
    assert_eq!(k("int new; delete;"), ["int"]);
    assert_eq!(k("namespace a { } int new;"), ["namespace", "int", "new"]);
    assert_eq!(k("#if x\nif (1) {}"), ["if"]);
}

#[test]
fn selectors() {
    for (src, name) in [
        ("- (void)a;", "a"),
        ("- a;", "a"),
        ("+a;", "a"),
        ("- (void) a : (int) x b : (int) y;", "a:b:"),
        ("- (void)a:x b:y;", "a:b:"),
        ("- (void)a:(int)x :(int)y;", "a::"),
        ("- (void):(int)x :(int)y;", "::"),
        ("- (void)a:(void (^)(int, id))block b:(int[2])c;", "a:b:"),
        ("- (void)a:(int)x, ...;", "a:"),
        ("- (void)a:(id)x, ... NS_REQUIRES_NIL_TERMINATION;", "a:"),
        ("- (void)a:(int)__unused x b:(__unused int)y;", "a:b:"),
        ("- (void)a:(NS_NOESCAPE id)x b:(id)NS_NOESCAPE y;", "a:b:"),
        ("- (void)a:(int)x __attribute__((unused)) b:(int)y;", "a:b:"),
        ("- (void)a:(int)x NS_SWIFT_NAME(f(a:b:));", "a:"),
        ("- (void)a NS_UNAVAILABLE;", "a"),
        ("- (nullable NSArray<id<P>> *)a\n    b:(int)y;", "a"),
        ("- (void)class;", "class"),
        ("- (void)a:(int)x\n        b:(int)y\n{\n}", "a:b:"),
        ("-(void)a:(int)x /* c */ b:(int)y;", "a:b:"),
        ("- (void)a:(int)\u{e9} \u{540d}:(int)y;", "a:\u{540d}:"),
    ] {
        assert_eq!(inside(src), [name], "{src}");
    }
    assert_eq!(inside("- (void)a\n- (void)b;\n- (void)c"), ["a", "b", "c"]);
}

#[test]
fn methods_in_an_implementation() {
    let s = syms("@implementation A\n- (void)a; { x(); }\n- (void)declared;\n- (int)b { return a\n - (b) - c; }\n+ (void)c {}\n- (void)d {\n}\n@end");
    assert_eq!(names(&s), ["A", "a", "b", "c", "d"]);
    assert!(find(&s, "b").3.ends_with("- c; }"));
    // Two headers of one body.
    let s =
        syms("@implementation A\n#if X\n- (void)a\n#else\n- (void)b:(int)c\n#endif\n{\n}\n@end");
    assert_eq!(names(&s), ["A", "a", "b:"]);
    assert_eq!(find(&s, "a").3, "- (void)a");
    assert!(find(&s, "b:").3.ends_with("{\n}"));
    // Braces that do not match end with the method, not the file.
    let s = syms("@implementation A\n- (void)a {\n  if (x) {\n}\n\n- (void)b {\n  }}\n}\n- (void)c {\n}\n@end\n@implementation B\n- (void)d {\n@end\nvoid f() {}\n");
    assert_eq!(names(&s), ["A", "a", "b", "c", "B", "d", "f"]);
    // A file of methods included in an implementation.
    assert_eq!(
        h("- (void)a { }\nstatic int x;\n+ (int)b:(int)c { }"),
        ["a", "x", "b:"]
    );
    // Blocks and messages in bodies declare nothing.
    assert_eq!(
        h("@implementation A\n- (void)a {\n  [x b:^(int c) { return @{@\"k\": @[ @1 ]}; } d:@selector(e:)];\n  int (^z)(void) = ^{ return 1; };\n}\n@end"),
        ["A", "a"]
    );
}

#[test]
fn properties() {
    for (src, want) in [
        ("@property int a;", vec!["a"]),
        ("@property (copy) NSString *a, *b;", vec!["a", "b"]),
        ("@property(nonatomic,strong)NSString*a;", vec!["a"]),
        ("@property NSString * _Nullable a;", vec!["a"]),
        ("@property NSString * __weak a;", vec!["a"]),
        ("@property id<A, B> a;", vec!["a"]),
        ("@property NSArray<NSArray<id> *> *a;", vec!["a"]),
        ("@property NSArray<void (^)(int, id)> *a;", vec!["a"]),
        (
            "@property (copy) void (^a)(int, id), (^b)(void);",
            vec!["a", "b"],
        ),
        ("@property (copy) id (^ _Nullable a)(id);", vec!["a"]),
        ("@property int (*a)(int);", vec!["a"]),
        ("@property id a NS_DEPRECATED_IOS(2_0, 3_0);", vec!["a"]),
        ("@property id a UI_APPEARANCE_SELECTOR;", vec!["a"]),
        ("@property id *a __attribute__((x)), b;", vec!["a", "b"]),
        ("@property IBOutlet UILabel *a;", vec!["a"]),
        ("@property (getter=isA, setter=b:) BOOL a;", vec!["a"]),
        ("@property unsigned long long a\n- (void)b;", vec!["a", "b"]),
        ("@property int a\n@property int b;", vec!["a", "b"]),
        ("@property;", vec![]),
        ("@property (", vec![]),
    ] {
        assert_eq!(inside(src), want, "{src}");
    }
}

#[test]
fn blocks_and_their_ends() {
    use SymbolKind::*;
    // Forward declarations, `@protocol(...)`, stray `@end`.
    assert_eq!(
        h("@class A, B;\n@protocol C, D;\n@protocol E;\n@end\nid f() { return @protocol(E); }"),
        ["f"]
    );
    let s = syms("@protocol P\n@end\n@protocol Q <P> @end\n@interface A(X)<P> @end\n@interface A () <P> {\n int x;\n}\n@end\n@interface G<K : id<P>, V> (Y) @end\n@interface NS::B @end\n@implementation A @end");
    assert_eq!(
        triples(&s),
        [
            ("P", Type, "protocol"),
            ("Q", Type, "protocol"),
            ("A(X)", Type, "category"),
            ("A", Type, "extension"),
            ("G(Y)", Type, "category"),
            ("NS", Type, "interface"),
            ("A", Type, "implementation"),
        ]
    );
    // One without `@end` ends at the next.
    let s = syms("@interface A\n- (void)a;\n@interface B\n- (void)b;\n@end\nint f() {}");
    assert_eq!(names(&s), ["A", "a", "B", "b", "f"]);
    assert_eq!(find(&s, "A").3, "@interface A\n- (void)a;");
    let s = syms("@implementation A\n- (void)a { }");
    assert_eq!(names(&s), ["A", "a"]);
    assert_eq!(h("@interface"), Vec::<String>::new());
    assert_eq!(h("@interface A"), ["A"]);
    // C code before and in a block.
    assert_eq!(
        h("NS_ASSUME_NONNULL_BEGIN\n@interface A\ntypedef enum { X } E;\n@end\nNS_ASSUME_NONNULL_END\nFOO_CLASS @interface B @end\n@implementation A\nstatic int k = 1;\nint g(int x) { return x; }\n- (void)m {}\nenum { Y };\n@end"),
        ["A", "E", "X", "B", "A", "k", "g", "m", "Y"]
    );
}

#[test]
fn c_declarations() {
    use SymbolKind::*;
    let s = syms("#import <a.h>\nNS_OPTIONS(int, O) { OA };\ntypedef NS_CLOSED_ENUM(int, C) { CA, CB };\ntypedef CF_ENUM(int) { DA };\nenum E { EA } e;\nUIKIT_EXTERN int skipped;\nextern int skipped2;\nint proto(int);\nNSString *const kA = @\"a\";\nNSString const *vA;\nstatic id (*fp)(int);\nTEST(Foo, Bar) { int x; }\nstatic inline void g(void) {}\nunion U { int a; };\n");
    assert_eq!(
        triples(&s),
        [
            ("O", Type, "enum"),
            ("OA", Constant, "enumerator"),
            ("C", Type, "enum"),
            ("CA", Constant, "enumerator"),
            ("CB", Constant, "enumerator"),
            ("DA", Constant, "enumerator"),
            ("E", Type, "enum"),
            ("EA", Constant, "enumerator"),
            ("kA", Constant, "const"),
            ("vA", Variable, "variable"),
            ("fp", Variable, "variable"),
            ("g", Function, "function"),
            ("U", Type, "union"),
        ]
    );
}

#[test]
fn type_arguments_and_protocol_lists() {
    let s = syms(
        "@import A;\nstatic NSDictionary<NSString *, NSArray<NSString *> *> *_info;\n\
         static id<P, Q> const kP = nil;\nNSArray<void (^)(id)> *Make(id<P> a) { return a; }\n\
         typedef NSArray<NSString *> *Names;\n\
         @implementation X { NSMutableSet<id<P>> *_s; }\n@end",
    );
    assert_eq!(names(&s), ["_info", "kP", "Make", "Names", "X"]);
    assert_eq!(find(&s, "kP").2, "const");
    assert_eq!(find(&s, "_info").2, "variable");
    assert_eq!(find(&s, "Make").2, "function");
}

#[test]
fn conditional_code() {
    // Balanced branches are all scanned, else the first.
    assert_eq!(
        h("#if A\nint a() {}\n#elif B\nint b() {}\n#else\nint c() {}\n#endif\nint d() {}"),
        ["a", "b", "c", "d"]
    );
    assert_eq!(
        h("#if A\nint a() {\n#else\nint b() {\n#endif\n}\nint c() {}"),
        ["a", "c"]
    );
    assert_eq!(
        h("#if A\n@interface A : X\n#else\n@interface A : Y\n#endif\n- (void)m;\n@end\n@interface B @end"),
        ["A", "m", "B"]
    );
    assert_eq!(
        h("#if A\n@interface A @end\n#else\n@interface B @end\n#endif"),
        ["A", "B"]
    );
    // Nested, never compiled, and not closed.
    assert_eq!(
        h("#if 0\nint a() {\n#if X\nint b() {}\n#endif\n#define Z\n#else\nint c() {}\n#endif\nint d() {}"),
        ["Z", "c", "d"]
    );
    assert_eq!(
        h("#if A\n#if B\nint a() {\n#else\nint b() {\n#endif\n}\n#else\nint c() {}\n#endif"),
        ["a", "c"]
    );
    assert_eq!(h("#if A\nint a() {}\n#else\nint b() {}"), ["a", "b"]);
    assert_eq!(h("#else\nint a() {}\n#endif\nint b() {}"), ["a", "b"]);
    assert_eq!(
        h("#define A(x) \\\n  int x() { \\\n  }\nint b() {}\nx # y\nint c() {}"),
        ["A", "b", "c"]
    );
}

/// C code in an `@implementation` (or outside one) with literals that start
/// with an `@`.
#[test]
fn at_expressions_in_c_code() {
    let c = "static NSString *const kZ = @\"a\";\nstatic NSNumber *num = @(A * b);\nstatic NSArray *arr = @[@\"a\", @1, @(x, y)];\nstatic NSDictionary *dict = @{@\"a\": @1, @\"b\": @{}};\nstatic SEL sel = @selector(a:b:);\nstatic const char *enc = @encode(struct x);\nstatic Protocol *pro = @protocol(P);\nstatic id Make(id a) {\n  @try { @throw a; } @catch (id e) { @synchronized(e) { } } @finally { }\n  if (@available(iOS 9, *)) { return @[@\"x\", @selector(y)]; }\n  @autoreleasepool { return @{@\"}\": @protocol(Q)}; }\n}\nNSString *const kLast = @\"b\" @\"c\";";
    let want = [
        ("kZ", "const"),
        ("num", "variable"),
        ("arr", "variable"),
        ("dict", "variable"),
        ("sel", "variable"),
        ("enc", "variable"),
        ("pro", "variable"),
        ("Make", "function"),
        ("kLast", "const"),
    ];
    let kinds = |s: &[S]| -> Vec<(String, String)> {
        s.iter().map(|x| (x.0.clone(), x.2.clone())).collect()
    };
    let want: Vec<(String, String)> = want
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
    let s = syms(&format!("#import <a.h>\n{c}\n- (void)m {{ }}\n"));
    assert_eq!(kinds(&s)[..9], want);
    let s = syms(&format!(
        "@implementation A\n{c}\n@synthesize q = _q;\n- (void)m {{ }}\n{c}\n@protocol F;\n@class G;\nstatic int z;\n@end\n"
    ));
    assert_eq!(kinds(&s)[1..10], want);
    assert_eq!(names(&s)[10], "m");
    assert_eq!(kinds(&s)[11..20], want);
    assert_eq!(names(&s)[20..], ["z"]);
    assert_eq!(find(&s, "num").3, "static NSNumber *num = @(A * b);");
    assert!(find(&s, "Make").3.ends_with("@protocol(Q)}; }\n}"));
    // The words between members.
    let s = syms("@interface A {\n}\n@public int x;\n@optional\n- (void)a;\n@protocol P;\n@required @property int b;\n@end");
    assert!(names(&s).ends_with(&["a", "b"]), "{s:?}");
}

/// A macro alone on its line before an `@` word names nothing.
#[test]
fn macros_before_at_words() {
    for src in [
        "NS_ASSUME_NONNULL_BEGIN\n@class Foo;",
        "MY_BEGIN_DECLS\n@import UIKit;",
        "Begin\n@class Foo, Bar;\n@protocol P;",
        "FOO\n@compatibility_alias A B;",
        "FOO(x)\n@class A;",
        "extern \"C\" {\nMY_BEGIN\n@class A;\n}",
        "@implementation Z\nMY_BEGIN\n@class A;\n@end",
    ] {
        let src = format!("{HEAD}{src}\nint f(void) {{ }}\nstatic id x = @[ (Foo *)a, id y ];");
        let mut s = n(&src);
        s.retain(|x| x != "Z");
        assert_eq!(s, ["f", "x"], "{src}");
    }
}

/// A method on the line after a macro call with no `;`.
#[test]
fn a_method_after_a_macro_call() {
    for macros in ["FOO(x)", "int x;\nFOO(x)", "FOO(x) BAR(y)"] {
        let s = syms(&format!(
            "@implementation A\n{macros}\n- (void)a {{ }}\n@end"
        ));
        assert_eq!(find(&s, "a").3, "- (void)a { }", "{macros}");
    }
}

/// Where spans end.
#[test]
fn ends_of_spans() {
    let s = syms("@interface A\n@property (nonatomic) int a, b;\n@property id c API(x(1));\nMACRO(x)\n- (void)m;\n@end\nint z;");
    assert_eq!(names(&s), ["A", "a", "b", "c", "m", "z"]);
    assert!(find(&s, "A").3.ends_with("- (void)m;\n@end"));
    assert_eq!(find(&s, "c").3, "@property id c API(x(1));");
    assert!(find(&s, "b").3.ends_with("b;"), "{s:?}");
    assert_eq!(find(&s, "m").3, "- (void)m;");
    let s = syms("@implementation A\nMACRO(x)\n- (void)m { }\nMACRO(y)\n+ (void)k { }\n@end");
    assert_eq!(names(&s), ["A", "m", "k"]);
    assert_eq!(find(&s, "k").3, "+ (void)k { }");
}

#[test]
fn cpp_declarations() {
    use SymbolKind::*;
    let s = syms(
        "#import <a.h>\nclass A : public B {\npublic:\n  A(int n) : B{n}, x_{n} {}\n  ~A() {}\n  bool operator==(const A &o) const { return true; }\n  operator bool() const { return x_; }\n  friend void f(A);\n  int x_;\n};\nusing Ids = int;\ntemplate <typename T> T Max(T a) { return a; }\ntypedef struct S { int s; } STag;\nint A::area() { return 1; }\nnamespace n { static int z = 1; }\nint last;\n",
    );
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("A", Method, "constructor"),
            ("~A", Method, "destructor"),
            ("operator==", Method, "operator"),
            ("operator bool", Method, "operator"),
            ("x_", Variable, "field"),
            ("Ids", Type, "using"),
            ("Max", Function, "function"),
            ("STag", Type, "typedef"),
            ("S", Type, "struct"),
            ("s", Variable, "field"),
            ("area", Method, "method"),
            ("n", Module, "namespace"),
            ("z", Variable, "variable"),
            ("last", Variable, "variable"),
        ]
    );
    // One C++ form is enough to read a file as C++ (`using` is C++ only).
    for one in [
        "int A::area() { return 1; }",
        "template <class T> T f(T a) {}",
    ] {
        let s = syms(&format!("#import <a.h>\n{one}\nusing X = int;"));
        assert_eq!(find(&s, "X").2, "using", "{one}");
    }
    let s = syms("#import <a.h>\nint f(int a) { return a ? b : c; }\nusing X = int;");
    assert_eq!(find(&s, "X").2, "variable");
    let s = syms("#import <a.h>\nstruct P { public: int a; };");
    assert_eq!(names(&s), ["P", "a"]);
}

#[test]
fn a_minus_in_an_expression_is_no_method() {
    let s = syms(
        "#import <a.h>\nint f(int b) {\n  return b\n    - (int)c;\n}\nint g(void) { return 1; }",
    );
    assert_eq!(names(&s), ["f", "g"]);
    assert!(find(&s, "f").3.ends_with("c;\n}"));
    // An `@` word in the middle of a line says nothing.
    let src = "hello world @interface Foo\nbar\n";
    assert!(syms(src).is_empty());
}

#[test]
fn unicode_and_line_ends() {
    let src = "\u{feff}#import <a.h>\r\n@interface \u{c9}t\u{e9} : B\r\n- (void)\u{540d}:(int)x;\u{2028}@end\r\nint\u{a0}f()\u{3000}{ }\r\n";
    assert_eq!(names(&syms(src)), ["\u{c9}t\u{e9}", "\u{540d}:", "f"]);
}

#[test]
fn deep_nesting_is_bounded() {
    let max = c::MAX_DEPTH;
    let nest = |d: usize| {
        let (a, b) = ("namespace a {\n".repeat(d), "}\n".repeat(d));
        ObjcExtractor
            .extract(&format!("{a}int f() {{ }}\n{b}"))
            .symbols
            .len()
    };
    assert_eq!(nest(10), 11);
    assert!(nest(50_000) <= max + 1);
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        ObjcExtractor.extract(&src);
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("extraction took over 20 s: {label:?}"))
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("", "\"", ""),
    ("#import <a>\n", "\"", ""),
    ("#import <a>\n", "\"a\n", ""),
    ("#import <a>\n", "\"\\\n", ""),
    ("#import <a>\n", "\\\"", ""),
    ("#import <a>\n", "\\\"", "\n\"a\""),
    ("x = 1;\n", "\\\"", ""),
    ("#import <a>\n@implementation A\n", "@\"a\" ", ""),
    ("#import <a>\n@implementation A\n", "@(", ""),
    (
        "#import <a>\n@implementation A\n",
        "static id a = @[@\"a\"];",
        "",
    ),
    ("#import <a>\n@implementation A\n", "@protocol(a) ", ""),
    ("#import <a>\n", "'", ""),
    ("#import <a>\n", "' ", ""),
    ("#import <a>\n", "1'0", ""),
    ("#import <a>\n", "1'", ""),
    ("#import <a>\n", "R\"(", ""),
    ("#import <a>\n", "R\"a(", ""),
    ("#import <a>\n", "R\"a()b\"", ""),
    ("#import <a>\n", "R\"", ""),
    ("#import <a>\n", "/*", ""),
    ("#import <a>\n", "/**/", ""),
    ("", "/**/", ""),
    ("", "//\n", ""),
    ("", "//\\\n", ""),
    ("#import <a>\n", "`", ""),
    ("", "#", ""),
    ("", "#\n", ""),
    ("", "#if 0\n", ""),
    ("", "#if 1\n", ""),
    ("", "#if X\n{\n#else\n", ""),
    ("", "#if X\n{\n#else\n{\n#endif\n", ""),
    ("", "#if X\n#else\n#endif\n", ""),
    ("", "#if X\n#if 0\n#else\n", ""),
    ("", "#else\n", ""),
    ("", "#endif\n", ""),
    ("", "#define A \\\n", ""),
    ("", "#define A\n", ""),
    ("", "x\n", ""),
    ("", "x ", ""),
    ("", "x(", ""),
    ("", "x y(", ""),
    ("", "x y() ", ""),
    ("", "@", ""),
    ("", "@end ", ""),
    ("", "@interface ", ""),
    ("", "@interface A ", ""),
    ("", "@interface A\n- (void)a;\n", ""),
    ("", "@interface A<", ""),
    ("@interface A", "<", ""),
    ("", "@interface A(", ""),
    ("", "@interface A {", ""),
    ("", "@interface A @end ", ""),
    ("", "@protocol A ", ""),
    ("", "@protocol A;", ""),
    ("", "@protocol ", ""),
    ("", "@implementation A\n- (void)a {\n", ""),
    ("@interface A\n", "@class ", ""),
    ("@interface A\n", "@class A;", ""),
    ("@interface A\n", "@synthesize a", ""),
    ("@interface A\n", "@optional ", ""),
    ("@interface A\n", "@property ", ""),
    ("@interface A\n", "@property (", ""),
    ("@interface A\n", "@property int a;", ""),
    ("@interface A\n@property int ", "a,", ""),
    ("@interface A\n@property int ", "a ", ""),
    ("@interface A\n@property int ", "A_B ", ""),
    ("@interface A\n@property int a ", "A_B ", ""),
    ("@interface A\n@property int ", "<", ""),
    ("@interface A\n@property int ", "(^a)", ""),
    ("@interface A\n@property int ", "(^", ""),
    ("@interface A\n@property int ", "(^const ", ""),
    ("@interface A\n@property int ", "*a ", ""),
    ("@interface A\n@property int a", "[", ""),
    ("@interface A\n", "-", ""),
    ("@interface A\n", "- ", ""),
    ("@interface A\n", "-\n", ""),
    ("@interface A\n", "- (", ""),
    ("@interface A\n", "- (void)", ""),
    ("@interface A\n", "- (void)a;", ""),
    ("@interface A\n", "- (void)a\n", ""),
    ("@interface A\n", "- (void)a {", ""),
    ("@interface A\n", "- (void)a {\n", ""),
    ("@interface A\n", "- (void)a:", ""),
    ("@interface A\n- (void)a", ":", ""),
    ("@interface A\n- (void)a", ":(int)b c", ""),
    ("@interface A\n- (void)a:", "__a ", ""),
    ("@interface A\n- (void)a:x ", "__a() ", ""),
    ("@interface A\n- (void)a:x ", "b ", ""),
    ("@interface A\n- (void)a:x ", "b(", ""),
    ("@interface A\n- (void)a ", "; {", ""),
    ("@implementation A\n", "- (void)a; {", ""),
    ("@implementation A\n", "- (void)a;\n", ""),
    ("@implementation A\n", "- (void)a { }\n", ""),
    ("@implementation A\n", "- (void)a { x(^{ }); }\n", ""),
    ("@implementation A\n- (void)a {", "[a b:", ""),
    ("@implementation A\n- (void)a {", "{", ""),
    ("@implementation A\n- (void)a {", "{", "}"),
    ("@implementation A\n", "int f() {", ""),
    ("@implementation A\n", "int f() { }", ""),
    ("#import <a>\n", "(", ""),
    ("#import <a>\n", "(", ")"),
    ("#import <a>\n", "[", ""),
    ("#import <a>\n", "{", ""),
    ("#import <a>\n", "}", ""),
    ("#import <a>\n", "{", "}"),
    ("#import <a>\n", "([{", ""),
    ("#import <a>\n", ";", ""),
    ("#import <a>\n", "A_B ", ""),
    ("#import <a>\n", "A_B\n", ""),
    ("#import <a>\n", "A_B(", ""),
    ("#import <a>\n", "A_B()\n", ""),
    ("#import <a>\n", "a = ", ""),
    ("#import <a>\n", "a = {", ""),
    ("#import <a>\n", "int a = 1, ", ""),
    ("#import <a>\n", "int a;", ""),
    ("#import <a>\n", "const ", ""),
    ("#import <a>\n", "a * const ", ""),
    ("#import <a>\n", "typedef ", ""),
    ("#import <a>\n", "typedef struct {", ""),
    ("#import <a>\n", "typedef NS_ENUM(", ""),
    ("#import <a>\n", "typedef NS_ENUM(a, b) {", ""),
    ("#import <a>\n", "typedef NS_ENUM(a, b) { c, };", ""),
    ("#import <a>\ntypedef NS_ENUM(a, b) {", "c,", "}"),
    ("#import <a>\ntypedef NS_ENUM(a, b) {", "c = (1), ", "}"),
    ("#import <a>\n", "NS_ENUM(a", ""),
    ("#import <a>\n", "enum {", ""),
    ("#import <a>\n", "struct a {", ""),
    ("#import <a>\n", "struct a ", ""),
    ("#import <a>\n", "extern \"C\" {", ""),
    ("#import <a>\n", "extern ", ""),
    ("#import <a>\n", "a<", ""),
    ("#import <a>\n", "a<b> ", ""),
    ("#import <a>\n", "a<b *, ", ""),
    ("#import <a>\n", "static id<", ""),
    ("#import <a>\n", "static id<a> b;", ""),
    ("#import <a>\n", "typedef a<", ""),
    ("#import <a>\n", "a<b *> *f(c<d> e) {}", ""),
    ("#import <a>\n", "a<(", ""),
    ("#import <a>\n", "int f(a<", ""),
    ("#import <a>\n@implementation a {\n", "a<", ""),
    ("#import <a>\n@interface a\n", "@property a<", ""),
    ("#import <a>\nnamespace a {}\n", "template <", ""),
    ("#import <a>\nnamespace a {}\n", "template <a> ", ""),
    ("#import <a>\nnamespace a {}\n", "a<", ""),
    ("#import <a>\nnamespace a {}\n", "a<b> ", ""),
    ("#import <a>\nnamespace a {}\n", "a::", ""),
    ("#import <a>\nnamespace a {}\n", "a::b(", ""),
    ("#import <a>\nnamespace a {}\n", "a::b() : c", ""),
    ("#import <a>\nnamespace a {}\n", "a::b() : c() ", ""),
    ("#import <a>\nnamespace a {}\nclass c {\n", "a b<", ""),
    ("#import <a>\nnamespace a {}\nclass c {\n", "public: ", ""),
    ("#import <a>\nnamespace a {}\nclass c {\n", "int a() {}", ""),
    ("#import <a>\nnamespace a {}\nclass c {\n", "int a = b<", ""),
    ("#import <a>\nnamespace a {}\n", "namespace b {", ""),
    ("#import <a>\nnamespace a {}\n", "operator ", ""),
    ("#import <a>\nnamespace a {}\n", "~a", ""),
    ("#import <a>\nnamespace a {}\n", "[[a]] ", ""),
    ("#import <a>\nnamespace a {}\n", "int x = a<b, ", ""),
    ("#import <a>\nnamespace a {}\n", "using a = ", ""),
];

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

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &ObjcExtractor.extract(src));
    }
}

#[test]
fn metadata() {
    assert_eq!(ObjcExtractor.language(), "objc");
    assert_eq!(ObjcExtractor.extensions(), ["m", "mm"]);
    assert!(ObjcExtractor.version().starts_with("objc-scan-1+tok"));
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
    fn spans_match_source(head in "(#import <a>\n|@import a;|)", src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!~|&%?^.,:\\\\\\-+_ \t\n\r\u{e9}\u{540d}\u{a9}\u{1f680}\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        let src = format!("{head}{src}");
        check(&src, &ObjcExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(#import <a>\n|@interface A|@interface A : B|@interface A \\(C\\)|@interface A \\(\\)|@implementation A|@protocol P|@protocol P;|@class A;|@end|@property|@property \\(copy\\) int \\*a, b;|@property void \\(\\^a\\)\\(int\\);|@synthesize a = b;|@optional|@private|@selector\\(a:\\)|@\"s\"|@\\{|@\\[|- \\(void\\)a|\\+ \\(id\\)b:\\(int\\)c|- \\(void\\)a \\{|- |\\+| d:\\(id\\)e|, \\.\\.\\.|;|\\{|\\}|\\(|\\)|\\[|\\]|<|>|\\^|int f\\(\\) \\{|int x = 1;|NSString \\*const k = @\"a\";|typedef |typedef NS_ENUM\\(a, E\\) \\{|NS_ENUM|struct S \\{|enum \\{ X, Y|union|class K \\{|class K : L \\{|namespace n \\{|template <class T> |public:|K::m\\(\\) \\{|K\\(\\) : a\\(1\\) \\{|~K\\(\\)|operator\\+\\(|using X = int;|extern \"C\" \\{|extern int y;|A_EXPORT |A_BEGIN\n|A_MACRO\\(x\\)\n|#if A\n|#if 0\n|#elif B\n|#else\n|#endif\n|#define M \\\\\n|#define N\\(x\\) x\n|\"|'|'a'|1'0|R\"\\(|\\)\"|// c|/\\* c \\*/|/\\*|=|,|:|::|\\*|&|\u{e9}|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n|\n| | | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &ObjcExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..4000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,@+-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &ObjcExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..4000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &ObjcExtractor.extract(&src));
        check(&SHAPES[..a], &ObjcExtractor.extract(&SHAPES[..a]));
    }
}
