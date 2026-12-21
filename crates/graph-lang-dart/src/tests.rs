use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.dart");

fn run(src: &str) -> Extraction {
    let out = DartExtractor.extract(src);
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
            ("Shape", Type, "class"),
            ("area", Method, "getter"),
            ("describe", Method, "method"),
            ("Circle", Type, "class"),
            ("unit", Constant, "const"),
            ("radius", Variable, "field"),
            ("_label", Variable, "field"),
            ("Circle", Method, "constructor"),
            ("Circle.unit", Method, "constructor"),
            ("Circle.fromJson", Method, "factory"),
            ("area", Method, "getter"),
            ("label", Method, "setter"),
            ("describe", Method, "method"),
            ("==", Method, "operator"),
            ("toJson", Method, "method"),
            ("Rect", Type, "class"),
            ("Rect", Method, "constructor"),
            ("w", Variable, "field"),
            ("diagonal", Variable, "field"),
            ("_count", Variable, "field"),
            ("onTap", Variable, "field"),
            ("area", Method, "getter"),
            ("fold", Method, "method"),
            ("Color", Type, "enum"),
            ("red", Constant, "enum value"),
            ("green", Constant, "enum value"),
            ("blue", Constant, "enum value"),
            ("Color", Method, "constructor"),
            ("rgb", Variable, "field"),
            ("Named", Type, "mixin"),
            ("displayName", Method, "getter"),
            ("Logger", Type, "mixin class"),
            ("RectX", Type, "extension"),
            ("perimeter", Method, "getter"),
            ("String", Type, "extension"),
            ("isBlank", Method, "getter"),
            ("Meters", Type, "extension type"),
            ("value", Variable, "field"),
            ("Json", Type, "typedef"),
            ("Callback", Type, "typedef"),
            ("defaultName", Constant, "const"),
            ("registry", Variable, "variable"),
            ("mode", Variable, "variable"),
            ("main", Function, "function"),
            ("origin", Function, "getter"),
        ]
    );
    let shape = &find(&s, "Shape").3;
    assert!(shape.starts_with("abstract interface class Shape {") && shape.ends_with('}'));
    assert_eq!(
        find(&s, "describe").3,
        "String describe() => '${runtimeType} with area ${area.toStringAsFixed(2)}';"
    );
    let circle = &find(&s, "Circle").3;
    assert!(circle.starts_with("@JsonSerializable()\nfinal class Circle"));
    assert_eq!(find(&s, "unit").3, "static const unit = 1.0;");
    assert_eq!(find(&s, "Circle.unit").3, "Circle.unit() : this(unit);");
    assert_eq!(
        find(&s, "Circle.fromJson").3,
        "factory Circle.fromJson(Map<String, dynamic> json) => _$CircleFromJson(json);"
    );
    assert_eq!(
        find(&s, "label").3,
        "set label(String value) => _label = value;"
    );
    assert!(find(&s, "==")
        .3
        .starts_with("bool operator ==(Object other) =>"));
    let rect_ctor = s
        .iter()
        .find(|x| x.0 == "Rect" && x.2 == "constructor")
        .unwrap();
    assert!(
        rect_ctor
            .3
            .starts_with("Rect(this.w, this.h) : assert(w >= 0)")
            && rect_ctor.3.ends_with('}')
    );
    assert_eq!(find(&s, "w").3, "final double w, h;");
    assert_eq!(find(&s, "onTap").3, "void Function(Rect)? onTap;");
    assert_eq!(find(&s, "red").3, "red(0xFF0000)");
    assert_eq!(find(&s, "blue").3, "blue(0x0000FF)");
    assert_eq!(find(&s, "Json").3, "typedef Json = Map<String, dynamic>;");
    assert_eq!(find(&s, "Callback").3, "typedef void Callback(int code);");
    assert_eq!(
        find(&s, "defaultName").3,
        "const defaultName = r'C:\\shapes\\';"
    );
    let main = &find(&s, "main").3;
    assert!(main.starts_with("void main() {") && main.ends_with('}'));
    assert_eq!(find(&s, "origin").3, "(int, int) get origin => (0, 0);");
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
    assert_eq!(
        class("/// A shape. /* nested */ still a comment { */"),
        [Comment]
    );
    assert_eq!(class("\"Circle ${'r=${radius}'}\""), [Literal]);
    assert_eq!(class("r'C:\\shapes\\'"), [Literal]);
    assert_eq!(class("'''\n${registry.length} shapes\n'''"), [Literal]);
    assert_eq!(class("_$CircleFromJson"), [Identifier]);
    assert_eq!(class("_$CircleToJson"), [Identifier]);
    assert!(class("class").iter().all(|c| *c == Keyword));
    assert!(class("final").iter().all(|c| *c == Keyword));
    assert!(class("mixin").iter().all(|c| *c == Identifier));
    assert!(class("get").iter().all(|c| *c == Identifier));
    let out = run("var a = Foo.new; var b = $x + a$b$;");
    let ids: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == Identifier)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(ids, ["a", "Foo", "new", "b", "$x", "a$b$"]);
}

/// The shared tokenizer splits these forms (which is why the crate lexes
/// them itself): interpolations holding quotes and braces, raw strings
/// ending in a backslash, nested comments.
#[test]
fn shared_tokenizer_would_split_interpolations_and_nested_comments() {
    use graph_core::tokenizer::tokenize_with;
    for src in [
        "'${m['}']}'",
        "\"${\"{\"}\"",
        "r'C:\\'",
        "/* a /* b */ { */",
        "'''${''' } '''}'''",
    ] {
        let shared = tokenize_with(src, TokenizerOptions::JAVASCRIPT);
        let shared_triple = tokenize_with(src, TokenizerOptions::PYTHON);
        assert!(shared.len() > 1 || shared_triple.len() > 1, "{src}");
        let (ours, error) = lex::tokenize(src);
        assert_eq!(ours.len(), 1, "{src}: {ours:?}");
        assert!(!error);
    }
}

#[test]
fn strings() {
    let src = "var a = 'x ${m[\"}\"]} y';\nvar b = \"${'${\"{\"}'}\";\nvar c = '''\n  ${'''}'''}\n''';\nvoid f() {}";
    assert_eq!(names(&syms(src)), ["a", "b", "c", "f"]);
    // Raw strings: no escapes, no interpolation.
    let s = syms("var a = r'\\';\nvar b = r\"${\";\nvar c = r'''\n'\n''';\nvar d = 1;");
    assert_eq!(names(&s), ["a", "b", "c", "d"]);
    // `$name` and escapes are text; an escaped quote does not end it.
    let s = syms("var a = 'it\\'s $x \\${y}';\nvar b = \"q\\\"\";\nvar c = 1;");
    assert_eq!(names(&s), ["a", "b", "c"]);
    // An interpolation may span lines; comments inside it.
    let s = syms("var a = '${list.map((e) {\n  return e;\n})}';\nvar b = '${x /* ' { */ }';\nvar c = '${ y // '\n}';\nvar d = 1;");
    assert_eq!(names(&s), ["a", "b", "c", "d"]);
    // An identifier ending in `r` before a quote is not a raw prefix, even
    // after a non-ASCII letter (which the identifier rule does not skip).
    let out = run("f(bar'x');");
    assert!(out.tokens.iter().any(|t| t.text == "bar"));
    let out = run("f(ér'\\'');");
    assert!(
        out.tokens.iter().any(|t| t.text == "ér"),
        "{:?}",
        out.tokens
    );
    assert!(
        out.tokens.iter().any(|t| t.text == "'\\''"),
        "{:?}",
        out.tokens
    );
}

#[test]
fn class_forms() {
    use SymbolKind::*;
    let s = syms("abstract class A<T extends Comparable<T>> extends B<T> with C, D implements E {}\nsealed class F {}\nbase class G {}\ninterface class H {}\nfinal class I {}\nabstract base mixin class J {}\nbase mixin K on A {}\nclass L = M with N;\naugment class O {}\nclass P extends Q<Map<String, int>> {}");
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("F", Type, "class"),
            ("G", Type, "class"),
            ("H", Type, "class"),
            ("I", Type, "class"),
            ("J", Type, "mixin class"),
            ("K", Type, "mixin"),
            ("L", Type, "class"),
            ("O", Type, "class"),
            ("P", Type, "class"),
        ]
    );
    assert_eq!(find(&s, "L").3, "class L = M with N;");
    // Nested declarations do not exist in Dart; members of each kind.
    let s = syms("class A {\n  A();\n  A.named(int x) : super.named(x);\n  const A.c();\n  A._internal();\n  factory A.f() = _A;\n  external factory A.ext();\n  static A? _i;\n  late final int x;\n  covariant num y = 0;\n  var z, zz;\n  external int get e;\n  int operator [](int i) => i;\n  void operator []=(int i, int v) {}\n  A operator -() => this;\n  bool operator <(A o) => true;\n  static T create<T>() => throw '';\n  Future<void> load() async {}\n  Stream<int> gen() async* {}\n  get untyped => 1;\n  set untyped(v) {}\n  m() {}\n}");
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("A", Method, "constructor"),
            ("A.named", Method, "constructor"),
            ("A.c", Method, "constructor"),
            ("A._internal", Method, "constructor"),
            ("A.f", Method, "factory"),
            ("A.ext", Method, "factory"),
            ("_i", Variable, "field"),
            ("x", Variable, "field"),
            ("y", Variable, "field"),
            ("z", Variable, "field"),
            ("e", Method, "getter"),
            ("[]", Method, "operator"),
            ("[]=", Method, "operator"),
            ("-", Method, "operator"),
            ("<", Method, "operator"),
            ("create", Method, "method"),
            ("load", Method, "method"),
            ("gen", Method, "method"),
            ("untyped", Method, "getter"),
            ("untyped", Method, "setter"),
            ("m", Method, "method"),
        ]
    );
    // Initializer lists with map literals and closures; a body after them.
    let s = syms("class A {\n  A() : m = {}, f = (() => 1), g = {'a': 1} {\n    init();\n  }\n  void after() {}\n}");
    assert_eq!(names(&s), ["A", "A", "after"]);
    assert!(
        s[1].3.starts_with("A() : m = {}") && s[1].3.ends_with("init();\n  }"),
        "{}",
        s[1].3
    );
    // A statement starting with `,` (found by proptest at 200,000 cases:
    // the name end was taken before the statement's first token).
    for src in [",;''A''A''", ",", ",;", "class A { , int x; }"] {
        run(src);
    }
    // A switch expression or closure in an initializer list is not the
    // body (found in the Dart SDK: the next constructor was swallowed).
    let s = syms("class A {\n  new a(int o) : x = switch (o) {\n    1 => 2,\n    _ => 0,\n  },\n  y = 1 {\n    init();\n  }\n  new b() : f = (() { return 1; }), x = 0, y = 0;\n  A.c() : f = () { return 1; }, x = 0, y = 0 { go(); }\n  @override\n  int x, y;\n}");
    assert_eq!(names(&s), ["A", "A.a", "A.b", "A.c", "x"]);
    assert!(s[1].3.ends_with("init();\n  }"), "{}", s[1].3);
    assert!(s[3].3.ends_with("{ go(); }"), "{}", s[3].3);
    // A map literal in a ternary (Dart SDK `_Invocation.method`) and a
    // switch expression followed by an operator are not the body.
    let s = syms("class C {\n  C(Map<int, int>? x)\n      : m = x == null\n          ? const <int, int>{}\n          : Map<int, int>.unmodifiable(x);\n  final Map<int, int> m;\n}");
    assert_eq!(names(&s), ["C", "C", "m"]);
    assert!(
        s[1].3.ends_with("Map<int, int>.unmodifiable(x);"),
        "{}",
        s[1].3
    );
    let s = syms(
        "class C { C(int a) : x = switch (a) { _ => 1 } + 1, y = 0; final int x, y; void f() {} }",
    );
    assert_eq!(names(&s), ["C", "C", "x", "f"]);
    assert!(s[1].3.ends_with("y = 0;"), "{}", s[1].3);
    // Known limit: a closure right before the body ends the span.
    let s = syms("class C { C.l() : cb = () { return 1; } { body(); } final Function cb; }");
    assert_eq!(s[1].3, "C.l() : cb = () { return 1; }");
    // Statements without a type or modifier are not variables.
    assert_eq!(
        names(&syms("void f() {}\nfoo;\nbar = 1;\nint ok = 1;")),
        ["f", "ok"]
    );
}

/// The declaring-constructor shorthand of primary constructors (Dart
/// 3.13): `new(...)`, `new name(...)`, `factory(...)`, `factory name(...)`
/// are named like the long forms; fields and methods named `factory` stay
/// what they are.
#[test]
fn constructor_shorthand() {
    use SymbolKind::*;
    let s = syms("class A {\n  new(this.x);\n  new named();\n  const new other() : x = 1;\n  @Deprecated('x')\n  const new deprecated({\n    this.x = 0,\n  });\n  const new _(this.x);\n  factory(int x) => A(x);\n  factory make() => A(1);\n  factory A.long() = A._;\n  const factory A() = A._;\n  final int x;\n}");
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("A", Method, "constructor"),
            ("A.named", Method, "constructor"),
            ("A.other", Method, "constructor"),
            ("A.deprecated", Method, "constructor"),
            ("A._", Method, "constructor"),
            ("A", Method, "factory"),
            ("A.make", Method, "factory"),
            ("A.long", Method, "factory"),
            ("A", Method, "factory"),
            ("x", Variable, "field"),
        ]
    );
    assert_eq!(find(&s, "A.other").3, "const new other() : x = 1;");
    assert!(find(&s, "A.deprecated")
        .3
        .starts_with("@Deprecated('x')\n  const new deprecated({"));
    assert_eq!(find(&s, "A.make").3, "factory make() => A(1);");
    // `factory` and `new` used otherwise.
    let s = syms("class B {\n  final x = new Foo();\n  Widget factory() => w;\n  final Factory factory;\n  late Factory factory2;\n  static C factory3() => C();\n  Factory get factory4 => f;\n  var factory = 1;\n}\nfactory() {}");
    assert_eq!(
        triples(&s),
        [
            ("B", Type, "class"),
            ("x", Variable, "field"),
            ("factory", Method, "method"),
            ("factory", Variable, "field"),
            ("factory2", Variable, "field"),
            ("factory3", Method, "method"),
            ("factory4", Method, "getter"),
            ("factory", Variable, "field"),
            ("factory", Function, "function"),
        ]
    );
    // An untyped `factory() {}` in a class is the unnamed factory.
    let s = syms("class C { factory() { return C._(); } }");
    assert_eq!(s[1].2, "factory");
    // `late` is part of a field's declaration.
    let s = syms("class D { late final int y; late var z = 1; }");
    assert_eq!(names(&s), ["D", "y", "z"]);
    assert_eq!(find(&s, "y").3, "late final int y;");
    // Statements starting with `,` (proptest at 200,000 cases).
    for src in [",;", "// c\n, x;", ",\n;", "class E { , int x; }"] {
        run(src);
    }
}

/// Primary-constructor headers declare fields with `final` / `var`.
#[test]
fn primary_constructor_fields() {
    let s = syms("class Point(final int x, var int y, int z);\nclass const Pair<T>(final T a, [final T? b]) {}\nclass Opt({required final String n, var int m = f(1, 2), int k = 0}) { void g() {} }\nenum E(final int v) { a(1); }");
    assert_eq!(
        names(&s),
        ["Point", "x", "y", "Pair", "a", "b", "Opt", "n", "m", "g", "E", "v", "a"]
    );
    assert_eq!(find(&s, "x").3, "final int x");
    assert_eq!(find(&s, "n").3, "required final String n");
    assert_eq!(find(&s, "Pair").2, "class");
    // Commas inside type arguments, records, function types, defaults and
    // annotation arguments do not end a parameter.
    let s = syms("class P(final Map<String, int> m, var List<int> l);\nextension type E(Map<String, int> map) {}\nclass N(final Map<String, List<Map<int, String>>> n, final (int, String) r, final void Function(int a, int b) cb);\nclass D([final List<int> a = const [1, 2], final Map<int, int> b = const {1: 2}, final Map<int, int> c = const <int, int>{}]);\nclass Q(@A(1, 2) final int x, {required final Set<int> s, var int t = 0});");
    assert_eq!(
        names(&s),
        ["P", "m", "l", "E", "map", "N", "n", "r", "cb", "D", "a", "b", "c", "Q", "x", "s", "t"]
    );
    assert_eq!(find(&s, "m").3, "final Map<String, int> m");
    assert_eq!(find(&s, "map").3, "Map<String, int> map");
    assert_eq!(
        find(&s, "n").3,
        "final Map<String, List<Map<int, String>>> n"
    );
    assert_eq!(find(&s, "cb").3, "final void Function(int a, int b) cb");
    assert_eq!(find(&s, "b").3, "final Map<int, int> b");
    assert_eq!(find(&s, "x").3, "@A(1, 2) final int x");
    // A comma after a nested closing `>`; a comparison in a default value.
    let s = syms("class R(final Map<List<int>, String> m, final int k);\nclass S([final bool a = x < y, final int b = 0]);");
    assert_eq!(names(&s), ["R", "m", "k", "S", "a", "b"]);
    assert_eq!(find(&s, "m").3, "final Map<List<int>, String> m");
}
#[test]
fn enums_extensions_and_typedefs() {
    let s = syms("enum E { a, b, c }\nenum F { x, y, }\nenum G { @deprecated p(1), q<int>.named(2); void m() {} }\nenum H { ; final int v = 1; }");
    assert_eq!(
        names(&s),
        ["E", "a", "b", "c", "F", "x", "y", "G", "p", "q", "m", "H", "v"]
    );
    assert_eq!(find(&s, "p").3, "@deprecated p(1)");
    assert_eq!(find(&s, "q").3, "q<int>.named(2)");
    let s = syms("extension StringX<T> on List<T> { int get n => length; }\nextension<T> on Set<T> { void f() {} }\nextension type const Id._(int v) implements Object { Id(this.v); }\ntypedef Cb<T> = void Function(T);\ntypedef T Old<T>(T x);\ntypedef Pair = (int, int);");
    assert_eq!(
        names(&s),
        ["StringX", "n", "Set", "f", "Id", "v", "Id", "Cb", "Old", "Pair"]
    );
    assert_eq!(find(&s, "v").3, "int v");
    // The representation field, with type arguments, a named constructor
    // or an annotation; none without a name.
    let s = syms("extension type E<T>(List<T> items) {}\nextension type F._(@a int raw) {}\nextension type G() {}");
    assert_eq!(names(&s), ["E", "items", "F", "raw", "G"]);
    assert_eq!(find(&s, "items").3, "List<T> items");
    assert_eq!(find(&s, "raw").3, "@a int raw");
}

#[test]
fn functions_and_variables() {
    use SymbolKind::*;
    let s = syms("void main(List<String> args) {\n  int local() => 1;\n  var x = 2;\n}\nFuture<void> run() async => await f();\nint get count => 1;\nset count(int v) {}\nT id<T>(T x) => x;\nvoid Function(int) maker() => (i) {};\n(int, String) pair() => (1, '');\nconst a = 1, b = 2;\nfinal Map<String, List<int>> m = {};\nString? n;\nexternal void native();\nvar (p, q) = (1, 2);");
    assert_eq!(
        triples(&s),
        [
            ("main", Function, "function"),
            ("run", Function, "function"),
            ("count", Function, "getter"),
            ("count", Function, "setter"),
            ("id", Function, "function"),
            ("maker", Function, "function"),
            ("pair", Function, "function"),
            ("a", Constant, "const"),
            ("m", Variable, "variable"),
            ("n", Variable, "variable"),
            ("native", Function, "function"),
        ]
    );
    assert_eq!(find(&s, "a").3, "const a = 1, b = 2;");
    // Directives are not symbols.
    let s = syms("library a.b;\nimport 'x.dart' show y hide z;\nexport 'w.dart';\npart 'p.dart';\npart of 'q.dart';\nlibrary;\nvoid f() {}");
    assert_eq!(names(&s), ["f"]);
}

/// Newer and unusual syntax keeps the file's other symbols.
#[test]
fn newer_syntax_keeps_symbols() {
    for (src, want) in [
        // Records, patterns, switch expressions.
        ("(int, {String name}) r() => (1, name: '');\nvoid z() {}", &["r", "z"][..]),
        ("void f(Object o) { if (o case [int a, int b]) {} final (x, y) = (1, 2); }\nvoid z() {}", &["f", "z"]),
        ("String g(Shape s) => switch (s) { Circle(:var r) => 'c$r', _ => '' };\nvoid z() {}", &["g", "z"]),
        // Class modifiers, extension types, augmentations.
        ("sealed class S {}\nfinal class T extends S {}\nvoid z() {}", &["S", "T", "z"]),
        ("augment class A { augment void f() {} }\nvoid z() {}", &["A", "f", "z"]),
        // Macros (experimental) and wildcards.
        ("@JsonCodable()\nclass M {}\nvoid z() {}", &["M", "z"]),
        ("void f(_, _) {}\nvoid z() {}", &["f", "z"]),
        // Null-aware elements, digit separators, dot shorthands.
        ("var l = [?a, 1_000_000];\nColor c = .red;\nvoid z() {}", &["l", "c", "z"]),
        // An unknown construct in a class body is skipped.
        ("class A { someFutureThing x { } int b = 1; }\nvoid z() {}", &["A", "b", "z"]),
        // Generated code: `$` names, part-of files.
        ("part of 'a.dart';\nA _$AFromJson(Map<String, dynamic> json) => A();\nvoid z() {}", &["_$AFromJson", "z"]),
    ] {
        assert_eq!(names(&syms(src)), want, "{src}");
    }
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "var a = 'open\nvoid f() {}",
        "var a = '''open\nvoid f() {}",
        "/* open /* nested */\nvoid f() {}",
        "var a = '${ open\nvoid f() {}",
        "var a = r\"open\nvoid f() {}",
        "var a = 'x\\\nvoid f() {}",
    ] {
        assert!(errors(src), "{src}");
    }
    // Unbalanced brackets are not errors: the scanner resynchronizes.
    for (src, want) in [
        ("void a() {\nvoid b() {}", &["a"][..]),
        ("}}\nvoid a() {}\n)\nvar b = 1;", &["a", "b"]),
        ("class A { void f() { }\nvar x = 1;", &["A", "f", "x"]),
    ] {
        assert_eq!(names(&syms(src)), want, "{src}");
    }
    for src in [
        "",
        "\u{feff}",
        "// c",
        "/* c */",
        "$",
        "r",
        "#!/usr/bin/env dart\n",
    ] {
        assert!(!errors(src), "{src}");
    }
}

/// Interpolations nested past the cap fail (and set `has_errors`); below
/// it they are one literal.
#[test]
fn interpolation_depth_cap() {
    let nest = |n: usize| {
        format!(
            "var a = {}x{};\nvoid f() {{}}",
            "'${".repeat(n),
            "}'".repeat(n)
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
        .spawn(move || DartExtractor.extract(&deep).has_errors)
        .unwrap();
    assert!(h.join().unwrap());
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}library x;\r\n\r\nclass Ünï {\r\n\u{a0}int é = 1;\u{3000}\r\n\u{a0}void ä() {}\r\n\u{a0}var b\u{2028}= 2;\u{85}\r}\r\nvoid 名前() {}\rvar z = 1;\r";
    let s = syms(src);
    assert_eq!(names(&s), ["Ünï", "é", "ä", "b", "名前", "z"]);
    assert_eq!(find(&s, "ä").3, "void ä() {}");
    for src in [
        "\u{feff}class A {}",
        "class\u{feff}A {}",
        "class A\u{feff}{}",
        "void f() {}\r",
    ] {
        let s = syms(src);
        assert_eq!(s.len(), 1, "{src:?}");
        assert!(!s[0].3.starts_with('\u{feff}'));
    }
}

#[test]
fn depth_limit() {
    // Dart has no nested classes, but a scanner fed one must stay bounded.
    let n = MAX_DEPTH + 8;
    let src = format!("{}{}", "class A { ".repeat(n), "}".repeat(n));
    assert_eq!(syms(&src).len(), MAX_DEPTH);
    let deep = format!("{}{}", "class A { ".repeat(300_000), "}".repeat(300_000));
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || DartExtractor.extract(&deep).symbols.len())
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
        DartExtractor.extract(&src);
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
        "'",
        "'''",
        "\"\"\"",
        "r'",
        "$",
        "${",
        "'${",
        "'''${",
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
        "=>",
        "class ",
        "class A ",
        "class A {",
        "class A<",
        "void f(",
        "f(",
        "A() : ",
        "A() : x = ",
        "operator ",
        "get ",
        "set x(",
        "var ",
        "final x = ",
        "static ",
        "enum E {",
        "a, ",
        "extension on ",
        "typedef ",
        "a$",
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
    let line = "class A { final int a; String f() => '${a}'; } ".repeat(70_000);
    let nested = format!(
        "var a = {}{};",
        "'${ '${".repeat(100_000),
        "}' }'".repeat(100_000)
    );
    let modifiers = format!("{}int f() {{}}", "static ".repeat(200_000));
    let annotations = format!("{}void f() {{}}", "@a ".repeat(200_000));
    let values = format!("enum E {{ {} }}", "a, ".repeat(200_000));
    for src in [line, nested, modifiers, annotations, values] {
        assert!(bounded(src) < std::time::Duration::from_secs(5));
    }
    let members: String = (0..100_000)
        .map(|i| format!("  void f{i}() {{}}\n"))
        .collect();
    let s = DartExtractor
        .extract(&format!("class A {{\n{members}}}\n"))
        .symbols;
    assert_eq!(s.len(), 100_001);
}

#[test]
fn metadata() {
    assert_eq!(DartExtractor.language(), "dart");
    assert_eq!(DartExtractor.extensions(), ["dart"]);
    assert!(DartExtractor.version().starts_with("dart-scan-1+tok"));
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
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!|&.,:?\\\\\\- \t\n\rré名\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check(&src, &DartExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(class A \\{|mixin M \\{|\\}|void f\\(\\) \\{|int get x => 1;|set x\\(v\\) \\{|A\\(this\\.a\\) : b = 1|A\\.n\\(\\);|factory A\\(\\) => A\\._\\(\\);|bool operator ==\\(o\\) => true;|var x = 1;|final int y;|static const z = 1;|enum E \\{|a, b;|extension X on Y \\{|extension type T\\(int i\\) \\{|typedef F = int;|@override|@Json\\(\\)|'\\$\\{|'\\$\\{ '\\}' |\\}'|'''|r'|_\\$x|/\\* /\\*|\\*/|//c|=>|;|\\{|\\(|\\)|<|>|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &DartExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..2500, noise in "[{}()\\[\\]<>;=\"'`$#/*@!|&.\\\\\t\n\r\u{feff}\u{a0}é]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &DartExtractor.extract(&src));
    }
}
