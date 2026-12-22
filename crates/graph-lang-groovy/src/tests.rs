use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/Shapes.groovy");
const BUILD: &str = include_str!("../tests/fixtures/build.gradle");

fn run_with(src: &str, gradle: bool) -> Extraction {
    let out = if gradle {
        GradleExtractor.extract(src)
    } else {
        GroovyExtractor.extract(src)
    };
    check(src, &out);
    out
}

fn run(src: &str) -> Extraction {
    run_with(src, false)
}

fn syms_with(src: &str, gradle: bool) -> Vec<S> {
    let out = run_with(src, gradle);
    assert!(!out.has_errors, "{src}");
    out.symbols
        .iter()
        .map(|s| {
            assert_eq!(s.owner, None);
            (
                s.name.clone(),
                s.kind,
                s.lang_kind.clone().unwrap_or_default(),
                src[s.span.start as usize..s.span.end as usize].to_string(),
            )
        })
        .collect()
}

fn syms(src: &str) -> Vec<S> {
    syms_with(src, false)
}

fn gsyms(src: &str) -> Vec<S> {
    syms_with(src, true)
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

/// Names of the symbols of `src` (Groovy), in order.
fn n(src: &str) -> Vec<String> {
    syms(src).into_iter().map(|x| x.0).collect()
}

/// Names of the symbols of `src` (Gradle), in order.
fn gn(src: &str) -> Vec<String> {
    gsyms(src).into_iter().map(|x| x.0).collect()
}

fn literals(src: &str) -> Vec<String> {
    run(src)
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.clone())
        .collect()
}

fn comments(src: &str) -> Vec<String> {
    run(src)
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Comment)
        .map(|t| t.text.clone())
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
        assert_eq!(s.owner, None);
    }
}

#[test]
fn fixture() {
    let s = syms(SHAPES);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("shapes.core", Module, "package"),
            ("Shape", Type, "class"),
            ("PI", Constant, "constant"),
            ("label", Variable, "field"),
            ("tags", Variable, "field"),
            ("owner", Variable, "property"),
            ("Shape", Method, "constructor"),
            ("area", Method, "method"),
            ("describe", Method, "method"),
            ("compareTo", Method, "method"),
            ("largest", Method, "method"),
            ("area is never negative", Method, "method"),
            ("Circle", Type, "class"),
            ("radius", Variable, "property"),
            ("Circle", Method, "constructor"),
            ("area", Method, "method"),
            ("unit", Variable, "property"),
            ("Drawable", Type, "interface"),
            ("FORMAT", Constant, "constant"),
            ("draw", Method, "method"),
            ("name", Method, "method"),
            ("Named", Type, "trait"),
            ("name", Variable, "property"),
            ("greet", Method, "method"),
            ("Color", Type, "enum"),
            ("RED", Constant, "enum_constant"),
            ("GREEN", Constant, "enum_constant"),
            ("BLUE", Constant, "enum_constant"),
            ("hex", Variable, "property"),
            ("Color", Method, "constructor"),
            ("pretty", Method, "method"),
            ("Tagged", Type, "annotation"),
            ("value", Method, "method"),
            ("weight", Method, "method"),
            ("counter", Variable, "variable"),
            ("helper", Function, "method"),
            ("render", Function, "method"),
        ]
    );
    let pkg = find(&s, "shapes.core");
    assert!(pkg.3.starts_with("package shapes.core\n"));
    assert!(pkg.3.ends_with("println render(new Circle(2))"));
    let shape = &s[1];
    assert!(shape.3.starts_with("@CompileStatic\nabstract class Shape"));
    assert!(shape.3.ends_with("assert area() >= 0\n    }\n}"));
    assert_eq!(find(&s, "PI").3, "static final double PI = 3.14159");
    assert_eq!(
        find(&s, "label").3,
        "private String label = \"shape ${-> name()} }\""
    );
    assert_eq!(s[7].3, "abstract double area()");
    assert!(find(&s, "describe")
        .3
        .ends_with("it + \"}\" }.join(',')}\"\n    }"));
    assert_eq!(
        find(&s, "compareTo").3,
        "@Override\n    int compareTo(Shape other) { area() <=> other.area() }"
    );
    assert!(find(&s, "area is never negative")
        .3
        .starts_with("def \"area is never negative\"() {"));
    assert_eq!(
        find(&s, "unit").3,
        "static Closure<Circle> unit = { new Circle(1) }"
    );
    assert_eq!(find(&s, "draw").3, "void draw(Map options)");
    assert_eq!(find(&s, "RED").3, "RED('#f00')");
    assert_eq!(
        find(&s, "GREEN").3,
        "GREEN('#0f0') {\n        @Override String pretty() { 'green!' }\n    }"
    );
    assert_eq!(find(&s, "value").3, "String value() default ''");
    assert_eq!(find(&s, "counter").3, "@Field int counter = 0");
    assert!(find(&s, "helper").3.ends_with("x + y\n}"));
    assert!(find(&s, "render").3.ends_with("s.describe()\n}"));
    // The Gradle extractor finds the same symbols in a Groovy file.
    assert_eq!(triples(&gsyms(SHAPES)), triples(&s));
}

#[test]
fn gradle_fixture() {
    let s = gsyms(BUILD);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("libVersion", Variable, "variable"),
            ("artifact", Variable, "variable"),
            ("printName", Function, "task"),
            ("hello", Function, "task"),
            ("copyDocs", Function, "task"),
            ("zipDocs", Function, "task"),
            ("quoted", Function, "task"),
            ("bare", Function, "task"),
            ("integrationTest", Function, "task"),
            ("legacy", Function, "task"),
            ("publishing", Variable, "variable"),
            ("publishAll", Function, "task"),
            ("versionOf", Function, "method"),
            ("Greeting", Type, "class"),
            ("message", Variable, "property"),
            ("greet", Method, "method"),
        ]
    );
    assert_eq!(
        find(&s, "printName").3,
        "task printName {\n        doLast { println project.name }\n    }"
    );
    assert!(find(&s, "hello").3.ends_with("${artifact}\"\n    }\n}"));
    assert!(find(&s, "copyDocs")
        .3
        .starts_with("task copyDocs(type: Copy, dependsOn: hello) {"));
    assert!(find(&s, "copyDocs").3.ends_with("include '**/*.md'\n}"));
    assert_eq!(
        find(&s, "zipDocs").3,
        "task('zipDocs', type: Zip) {\n    from copyDocs\n}"
    );
    assert_eq!(
        find(&s, "quoted").3,
        "task \"quoted\" << {\n    println 'old style'\n}"
    );
    assert_eq!(find(&s, "bare").3, "task bare");
    assert_eq!(
        find(&s, "integrationTest").3,
        "tasks.register(\"integrationTest\", Test) {\n    useJUnitPlatform()\n}"
    );
    assert!(find(&s, "legacy")
        .3
        .starts_with("tasks.create(name: 'legacy', type: Exec) {"));
    assert!(find(&s, "publishing")
        .3
        .starts_with("def publishing = tasks.register('publishAll') {"));
    assert_eq!(
        find(&s, "publishAll").3,
        "tasks.register('publishAll') {\n    dependsOn tasks.named('hello')\n}"
    );
    assert_eq!(find(&s, "message").3, "@Input\n    String message = 'hi'");
    // Read as plain Groovy, the script has no tasks.
    let plain = syms(BUILD);
    assert_eq!(
        names(&plain),
        [
            "libVersion",
            "artifact",
            "publishing",
            "versionOf",
            "Greeting",
            "message",
            "greet"
        ]
    );
}

#[test]
fn types() {
    use SymbolKind::*;
    let src = "class A {}\ninterface B extends C, D {}\ntrait T implements B {}\nenum E { X }\n@interface Ann {}\nrecord P(int x, int y) {}\nabstract class F<T extends Comparable<T>> extends G<T> implements H, I {\n}\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("B", Type, "interface"),
            ("T", Type, "trait"),
            ("E", Type, "enum"),
            ("X", Constant, "enum_constant"),
            ("Ann", Type, "annotation"),
            ("P", Type, "record"),
            ("F", Type, "class"),
        ]
    );
    assert_eq!(find(&s, "A").3, "class A {}");
    assert_eq!(find(&s, "B").3, "interface B extends C, D {}");
    assert_eq!(find(&s, "Ann").3, "@interface Ann {}");
    assert_eq!(find(&s, "P").3, "record P(int x, int y) {}");
    assert!(find(&s, "F").3.starts_with("abstract class F<T"));
    assert!(find(&s, "F").3.ends_with("implements H, I {\n}"));
    // Nested and inner types; a body on the next line.
    let s = syms("class Outer\n{\n  static class Inner { enum K { A, B } }\n  interface Cb { void call() }\n}\n");
    assert_eq!(names(&s), ["Outer", "Inner", "K", "A", "B", "Cb", "call"]);
    // `trait` and `record` are names too; `.class` is no declaration.
    assert_eq!(
        n("def trait = 1\ndef record = [:]\nprintln Foo.class\nclass\n"),
        ["trait", "record"]
    );
    // The name is on the keyword's line; a package has no modifiers.
    assert!(n("class\nFoo { }\n").is_empty());
    assert!(n("final package a.b\n").is_empty());
    // A class without a body, or with a header that is none, is no symbol.
    assert!(n("class Foo\nclass = 3\nclass Bar + 1 {}\n").is_empty());
}

#[test]
fn methods_and_constructors() {
    use SymbolKind::*;
    let src = "class A {\n  A() {}\n  private A(int x) { this() }\n  def run() { 1 }\n  void stop() throws IOException, java.io.EOFException { }\n  static main(args) { }\n  public <T> List<T> all(Class<T> c) { [] }\n  String[] names() { [] }\n  def 'quoted name'() { }\n  void \"with $x\"(int a) { }\n  java.util.List<String> q() { null }\n  abstract void later()\n  native int fast(int a)\n  protected synchronized final void sync()\n  {\n  }\n}\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("A", Method, "constructor"),
            ("A", Method, "constructor"),
            ("run", Method, "method"),
            ("stop", Method, "method"),
            ("main", Method, "method"),
            ("all", Method, "method"),
            ("names", Method, "method"),
            ("quoted name", Method, "method"),
            ("with $x", Method, "method"),
            ("q", Method, "method"),
            ("later", Method, "method"),
            ("fast", Method, "method"),
            ("sync", Method, "method"),
        ]
    );
    assert_eq!(s[1].3, "A() {}");
    assert_eq!(s[2].3, "private A(int x) { this() }");
    assert_eq!(
        find(&s, "stop").3,
        "void stop() throws IOException, java.io.EOFException { }"
    );
    assert_eq!(find(&s, "later").3, "abstract void later()");
    assert_eq!(find(&s, "fast").3, "native int fast(int a)");
    assert_eq!(
        find(&s, "sync").3,
        "protected synchronized final void sync()\n  {\n  }"
    );
    // In a class, a call or a method without a body is no method.
    assert_eq!(
        n("class B {\n  String broken(int x)\n  foo(1) { }\n  B(int x)\n}\n"),
        ["B"]
    );
}

#[test]
fn script_methods_and_variables() {
    use SymbolKind::*;
    let src = "def greet(name) { \"hi $name\" }\nString shout(String s) { s.toUpperCase() }\nvoid run() {\n}\nstatic int twice(int x) { x * 2 }\nint count = 3\nfinal LIMIT = 10\ndef (a, b) = [1, 2]\nvar v = 1\nMap<String, List<Integer>> table = [:]\nList<String> xs\nprintln greet('x')\nfoo bar = 1\nprintln shout(x) { it }\nexecute run(1) { }\nFoo.bar baz(x) { }\nresult = compute(1)\nx == y\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("greet", Function, "method"),
            ("shout", Function, "method"),
            ("run", Function, "method"),
            ("twice", Function, "method"),
            ("count", Variable, "variable"),
            ("LIMIT", Variable, "variable"),
            ("v", Variable, "variable"),
            ("table", Variable, "variable"),
        ]
    );
    assert_eq!(find(&s, "greet").3, "def greet(name) { \"hi $name\" }");
    assert_eq!(find(&s, "run").3, "void run() {\n}");
    assert_eq!(find(&s, "count").3, "int count = 3");
    assert_eq!(
        find(&s, "table").3,
        "Map<String, List<Integer>> table = [:]"
    );
    // A capitalized call with a closure whose arguments are no
    // parameters is a call.
    assert!(n("Assert that(1) { }\nCheck it(name: 'x') { }\nRun go('a') { }\n").is_empty());
    assert_eq!(n("Result go(String a, int b = 2) { }\n"), ["go"]);
}

#[test]
fn fields_and_properties() {
    use SymbolKind::*;
    let src = "class A {\n  String name\n  private int count = 0\n  static final String KEY = 'k'\n  public static final int MAX = 1,\n      MIN = 0\n  def anything\n  final List<String> items = [\n    'a',\n    'b'\n  ]\n  static constraints = {\n    name blank: false\n  }\n  @Lazy Map cache = [:]\n  protected foo.Bar bar;  int after\n  long total = a +\n      b\n  def chained = list\n      .findAll { it }\n      .size()\n  volatile boolean on\n}\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("name", Variable, "property"),
            ("count", Variable, "field"),
            ("KEY", Constant, "constant"),
            ("MAX", Constant, "constant"),
            ("anything", Variable, "property"),
            ("items", Variable, "property"),
            ("constraints", Variable, "property"),
            ("cache", Variable, "property"),
            ("bar", Variable, "field"),
            ("after", Variable, "property"),
            ("total", Variable, "property"),
            ("chained", Variable, "property"),
            ("on", Variable, "property"),
        ]
    );
    assert_eq!(find(&s, "name").3, "String name");
    assert_eq!(
        find(&s, "MAX").3,
        "public static final int MAX = 1,\n      MIN = 0"
    );
    assert_eq!(
        find(&s, "items").3,
        "final List<String> items = [\n    'a',\n    'b'\n  ]"
    );
    assert_eq!(
        find(&s, "constraints").3,
        "static constraints = {\n    name blank: false\n  }"
    );
    assert_eq!(find(&s, "bar").3, "protected foo.Bar bar");
    assert_eq!(find(&s, "after").3, "int after");
    assert_eq!(find(&s, "total").3, "long total = a +\n      b");
    assert_eq!(
        find(&s, "chained").3,
        "def chained = list\n      .findAll { it }\n      .size()"
    );
    // `i++` ends its statement; an interface's fields are constants.
    let s = syms("interface I {\n  int A = 1\n  String B = 'b'\n}\nclass C {\n  static int n = k++\n  int m\n}\n");
    assert_eq!(
        triples(&s),
        [
            ("I", Type, "interface"),
            ("A", Constant, "constant"),
            ("B", Constant, "constant"),
            ("C", Type, "class"),
            ("n", Variable, "property"),
            ("m", Variable, "property"),
        ]
    );
    assert_eq!(find(&s, "n").3, "static int n = k++");
}

#[test]
fn enums() {
    let src = "enum Planet {\n  MERCURY(3.3e+23, 2.4e6),\n  @Deprecated PLUTO(1, 1) { double g() { 0 } },\n  EARTH\n\n  final double mass\n  Planet(double m, double r) { mass = m }\n  double g() { 1 }\n}\nenum Empty {}\nenum Flags { A, B, C, }\nenum Op { PLUS, MINUS; int apply(int a) { a } }\nenum M {\n  static final int K = 1\n  String name\n}\n";
    let s = syms(src);
    assert_eq!(
        names(&s),
        [
            "Planet", "MERCURY", "PLUTO", "EARTH", "mass", "Planet", "g", "Empty", "Flags", "A",
            "B", "C", "Op", "PLUS", "MINUS", "apply", "M", "K", "name"
        ]
    );
    assert_eq!(find(&s, "MERCURY").3, "MERCURY(3.3e+23, 2.4e6)");
    assert_eq!(
        find(&s, "PLUTO").3,
        "@Deprecated PLUTO(1, 1) { double g() { 0 } }"
    );
    assert_eq!(s[5].2, "constructor");
    assert_eq!(find(&s, "EARTH").3, "EARTH");
    // A constructor is no constant, even first in the body or after a
    // trailing comma.
    let s = syms("enum E { E(int x) { } }\nenum F {\n  A,\n  F() { }\n}\n");
    assert_eq!(
        triples(&s),
        [
            ("E", SymbolKind::Type, "enum"),
            ("E", SymbolKind::Method, "constructor"),
            ("F", SymbolKind::Type, "enum"),
            ("A", SymbolKind::Constant, "enum_constant"),
            ("F", SymbolKind::Method, "constructor"),
        ]
    );
}

#[test]
fn packages() {
    let s = syms("// header\npackage com.example.app\n\nclass A {}\n");
    assert_eq!(names(&s), ["com.example.app", "A"]);
    assert_eq!(s[0].3, "package com.example.app\n\nclass A {}");
    assert_eq!(s[0].1, SymbolKind::Module);
    // Not a package: no name, inside a class.
    assert_eq!(n("package\nclass A { package x }\n"), ["A"]);
    assert_eq!(n("package a.b;\nimport x.Y\ndef f() {}\n"), ["a.b", "f"]);
}

#[test]
fn gradle_tasks() {
    use SymbolKind::*;
    let src = "task a\ntask b { }\ntask c(type: Copy) { from 'x' }\ntask d(type: Jar)\ntask 'e'\ntask \"f\" { }\ntask('g')\ntask('h') { }\ntask(\"i\", type: Zip) { }\ntask(name: 'j', type: Zip)\ntask(k) { }\ntask l << { println 1 }\ntask m(dependsOn: [a, b]) {\n  doLast { }\n}\ntasks.register('n')\ntasks.register(\"o\", Copy) { }\ntasks.create('p') { }\ntasks.create(name: 'q', type: Copy)\nproject.tasks.register('r', Jar) {\n}\n";
    let s = gsyms(src);
    let want: Vec<String> = "abcdefghijklmnopqr".chars().map(String::from).collect();
    assert_eq!(names(&s), want);
    assert!(s.iter().all(|x| x.1 == Function && x.2 == "task"));
    assert_eq!(find(&s, "a").3, "task a");
    assert_eq!(find(&s, "c").3, "task c(type: Copy) { from 'x' }");
    assert_eq!(find(&s, "d").3, "task d(type: Jar)");
    assert_eq!(find(&s, "g").3, "task('g')");
    assert_eq!(find(&s, "j").3, "task(name: 'j', type: Zip)");
    assert_eq!(find(&s, "l").3, "task l << { println 1 }");
    assert_eq!(find(&s, "n").3, "tasks.register('n')");
    assert_eq!(find(&s, "q").3, "tasks.create(name: 'q', type: Copy)");
    assert_eq!(find(&s, "r").3, "tasks.register('r', Jar) {\n}");
    // Tasks inside configuration blocks, at any depth; not inside a
    // task's own closure or a method.
    let src = "subprojects {\n  afterEvaluate {\n    task inner { doLast { task notMe } }\n    tasks.register('reg') { tasks.register('nested') }\n  }\n}\ndef f() { task local }\n";
    assert_eq!(gn(src), ["inner", "reg", "f"]);
    // No tasks: configuration, computed names, uses of a variable `task`.
    let src = "tasks.named('x') { }\ntasks.withType(Test) { }\ntasks.register(name) { }\ntask \"gen$variant\" { }\ntask = 5\ntask.dependsOn other\ntasks.each { task -> task.enabled = false }\ntask(x).doLast { }\ntask a b\ntask\ntasks.register()\ntasks.register\ntask()\n";
    assert!(gn(src).is_empty(), "{:?}", gn(src));
    // A Groovy file has no tasks.
    assert!(n("task a { }\ntasks.register('b')\n").is_empty());
}

/// QA of #447 (G-3): a method may start with its type parameters.
#[test]
fn generic_methods_without_modifiers() {
    use SymbolKind::*;
    let src = "interface Reg {\n    <T extends Service> Iterable<T> getServices()\n    <T> T getService(Class<T> interfaceType)\n    void plain()\n}\n";
    let s = syms(src);
    assert_eq!(names(&s), ["Reg", "getServices", "getService", "plain"]);
    assert_eq!(
        find(&s, "getServices").3,
        "<T extends Service> Iterable<T> getServices()"
    );
    assert_eq!(
        find(&s, "getService").3,
        "<T> T getService(Class<T> interfaceType)"
    );
    assert_eq!(find(&s, "getService").1, Method);
    let src = "class Impl {\n    <T> T make(Class<T> c) { c.newInstance() }\n    <K, V> Map<K, V> pair(K k, V v) { [(k): v] }\n    public <T> T pub(Class<T> c) { null }\n    def <T> T withDef(Class<T> c) { null }\n    static <T> List<T> listOf(T t) { [t] }\n    @Override <T extends Comparable<? super T>> T max(List<T> l) { null }\n    <T> T[] arr(T... ts) { ts }\n    void after() {}\n}\n";
    assert_eq!(
        n(src),
        ["Impl", "make", "pair", "pub", "withDef", "listOf", "max", "arr", "after"]
    );
    assert_eq!(
        find(&syms(src), "pair").3,
        "<K, V> Map<K, V> pair(K k, V v) { [(k): v] }"
    );
    // At script level, a function.
    let s = syms("<T> T scriptGeneric(T t) { t }\ndef x = 1\n");
    assert_eq!(
        triples(&s),
        [
            ("scriptGeneric", Function, "method"),
            ("x", Variable, "variable")
        ]
    );
    // Not type parameters, or no typed method after them: nothing.
    for src in [
        "a < b > c(d)\n",
        "a <b> c(d) { }\n",
        "x = y\n<b> c(d) { }\n",
        "x = y\n< T > t(d)\n",
        "<T> T\n",
        "<T> T field\n",
        "<T> T field = 1\n",
        "<T> make(x) { }\n",
        "<T + 1> T make(x) { }\n",
        "<T, 'a'> T make(x) { }\n",
        "<T> T make\n(x) { }\n",
        "<t> T make(x) { }\n",
        "<T T make(T x) { }\n",
        "<T>> T make(T x) { }\n",
        "<> T make(T x) { }\n",
    ] {
        assert!(n(src).is_empty(), "{src}: {:?}", n(src));
    }
    for src in [
        "class A {\n  <T> T field\n  <T> noType(x) { }\n  <t> T low(x) { }\n  <T + 1> T make(x) { }\n}\n",
        "class A {\n  def m() { }\n  < b > c(d)\n}\n",
    ] {
        let got = n(src);
        assert!(got == ["A"] || got == ["A", "m"], "{src}: {got:?}");
    }
    assert_eq!(n("class A {\n  <T> T make\n  (x) { }\n}\n"), ["A"]);
    assert_eq!(n("class A {\n  <T + 1> T make(T x) { }\n  <T = 1> T other(T x) { }\n  <T(1)> T third(T x) { }\n}\n"), ["A"]);
    assert!(n("<T + 1> T make(T x) { }\n<T ; U> T other(T x) { }\n").is_empty());
    // Longer than a header may be: not type parameters.
    let long = format!("<T{}> T make(T x) {{ }}\n", ", U".repeat(40));
    assert!(n(&long).is_empty());
    let ok = format!("<T{}> T make(T x) {{ }}\n", ", U".repeat(20));
    assert_eq!(n(&ok), ["make"]);
}

/// QA of #447 (G-1): a bodiless method's `throws` list ends at its last
/// name.
#[test]
fn throws_does_not_swallow_the_next_declaration() {
    let src = "interface Svc2 {\n    String find(String id) throws NotFound\n    void save2(Map m)\n    void both() throws A, b.C,\n        D\n    int last()\n}\n";
    let s = syms(src);
    assert_eq!(names(&s), ["Svc2", "find", "save2", "both", "last"]);
    assert_eq!(find(&s, "find").3, "String find(String id) throws NotFound");
    assert_eq!(find(&s, "save2").3, "void save2(Map m)");
    assert_eq!(find(&s, "both").3, "void both() throws A, b.C,\n        D");
    let src = "abstract class A {\n    abstract void a() throws X\n    String name\n    void b() throws X, Y { }\n    void c() throws X\n    { }\n    def d\n}\n";
    let s = syms(src);
    assert_eq!(names(&s), ["A", "a", "name", "b", "c", "d"]);
    assert_eq!(find(&s, "a").3, "abstract void a() throws X");
    assert_eq!(find(&s, "b").3, "void b() throws X, Y { }");
    assert_eq!(find(&s, "c").3, "void c() throws X\n    { }");
}

/// QA of #447 (G-2, N5): more task forms.
#[test]
fn gradle_task_forms() {
    use SymbolKind::*;
    let src = "task a(dependsOn: \"x\") doLast {\n  println 1\n}\ntask c(type: Copy).doLast { }\ntask e doLast { }\nfinal lint = task lintAll { }\next.all = task everything(type: Zip) { }\nother = task 'quoted'\n";
    let s = gsyms(src);
    assert_eq!(
        triples(&s),
        [
            ("a", Function, "task"),
            ("c", Function, "task"),
            ("e", Function, "task"),
            ("lint", Variable, "variable"),
            ("lintAll", Function, "task"),
            ("everything", Function, "task"),
            ("quoted", Function, "task"),
        ]
    );
    assert_eq!(
        find(&s, "a").3,
        "task a(dependsOn: \"x\") doLast {\n  println 1\n}"
    );
    assert_eq!(find(&s, "c").3, "task c(type: Copy).doLast { }");
    assert_eq!(find(&s, "e").3, "task e doLast { }");
    assert_eq!(find(&s, "lint").3, "final lint = task lintAll { }");
    assert_eq!(find(&s, "lintAll").3, "task lintAll { }");
    assert_eq!(find(&s, "everything").3, "task everything(type: Zip) { }");
    // Not tasks.
    let src = "task a b\ntask a b\n{ }\nx == task y { }\nx != task y2 { }\nx <= task y3 { }\nx = task\nx = tasks\ntask(x).doLast { }\nmytask z { }\n";
    assert!(gn(src).is_empty(), "{:?}", gn(src));
    // `tasks.register('a')` ends at its line when the brace starts the
    // next one.
    let s = gsyms("tasks.register('a')\n{ println 1 }\n");
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].3, "tasks.register('a')");
    // No task in a type's body.
    assert_eq!(gn("class Holder { task inClass { } }\n"), ["Holder"]);
    assert_eq!(
        gn("class Holder { def x = task inClass { }\n def y = tasks.register('z') }\n"),
        ["Holder", "x", "y"]
    );
    // A Groovy file has none of these.
    assert_eq!(
        n("final lint = task lintAll { }\ntask e doLast { }\n"),
        ["lint"]
    );
}

/// QA of #447 (N1): `non-sealed`, headers split over lines, script
/// variables of a primitive type without an initializer.
#[test]
fn split_headers_and_small_forms() {
    use SymbolKind::*;
    assert_eq!(
        n("sealed interface S permits A, B {}\nfinal class A implements S {}\nnon-sealed class B implements S {}\nclass C { non-sealed static class D extends C {} }\n"),
        ["S", "A", "B", "C", "D"]
    );
    assert_eq!(
        find(&syms("non-sealed class B implements S {}\n"), "B").3,
        "non-sealed class B implements S {}"
    );
    // `non - sealed`, `non-sealed` without a declaration: nothing.
    for src in [
        "non - sealed class B {}\n",
        "x = non-sealed\n",
        "non-sealed\n",
        "non-\n",
    ] {
        assert!(n(src).is_empty(), "{src}: {:?}", n(src));
    }
    assert!(n("x = non-sealed\nnon-sealed\nnon-\nnon\n").is_empty());
    assert!(n("non-static class B {}\nnon-x class C {}\n").is_empty());
    // A split header is its method, not a field named by the type.
    let src = "class A {\n    public\n    String\n    toString() { 'a' }\n    private <T> T\n    bar(T t) { t }\n    static int\n    count() { 1 }\n    def after() { }\n}\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("toString", Method, "method"),
            ("bar", Method, "method"),
            ("count", Method, "method"),
            ("after", Method, "method"),
        ]
    );
    assert_eq!(
        find(&s, "toString").3,
        "public\n    String\n    toString() { 'a' }"
    );
    assert_eq!(find(&s, "bar").3, "private <T> T\n    bar(T t) { t }");
    // Without a modifier, or with a type that does not look like one, the
    // lines stay apart.
    assert_eq!(
        n("class A {\n  def x\n  A(int i) { }\n  final y\n  def m() { }\n}\n"),
        ["A", "x", "A", "y", "m"]
    );
    assert_eq!(
        n("def x\nfoo(1) { }\nfinal y\nbar(2) { }\nString s = 'a'\nbaz(3) { }\n"),
        ["x", "y", "s"]
    );
    assert!(n("Foo\nbar(x) { }\n").is_empty());
    assert_eq!(n("class A {\n  Foo\n  bar(x) { }\n}\n"), ["A"]);
    // Script variables: a primitive type needs no initializer.
    let s = syms("boolean flag\nint count\nlong[] ids\ndouble a, b\nint n = 1\nString s\nFoo bar\nvoid nothing\nboolean\nint 5\nprintln flag\n");
    assert_eq!(names(&s), ["flag", "count", "ids", "a", "n"]);
    assert!(s.iter().all(|x| x.1 == Variable && x.2 == "variable"));
    assert_eq!(find(&s, "flag").3, "boolean flag");
}

#[test]
fn strings_are_single_tokens() {
    let src = "a = 'it\\'s } {'\nb = \"q \\\" ${x + \"}\" + '}' + /}/} $y.z { \"\nc = '''multi\n' '' } {\n'''\nd = \"\"\"multi ${ [1].collect { \"\"\"inner ${it}\"\"\" } } \"\" } {\n\"\"\"\ne = ''\nf = \"\"\n";
    assert_eq!(
        literals(src),
        [
            "'it\\'s } {'",
            "\"q \\\" ${x + \"}\" + '}' + /}/} $y.z { \"",
            "'''multi\n' '' } {\n'''",
            "\"\"\"multi ${ [1].collect { \"\"\"inner ${it}\"\"\" } } \"\" } {\n\"\"\"",
            "''",
            "\"\""
        ]
    );
    // An interpolation over lines in a one-line GString; a `\` before the
    // line break continues a string.
    assert_eq!(
        literals(
            "x = \"a ${list.collect {\n  it * 2 // }\n}} b\"\ny = 'a \\\n b'\nz = \"a \\\r\n b\"\n"
        ),
        [
            "\"a ${list.collect {\n  it * 2 // }\n}} b\"",
            "2",
            "'a \\\n b'",
            "\"a \\\r\n b\""
        ]
        .iter()
        .filter(|l| *l != &"2")
        .cloned()
        .collect::<Vec<_>>()
    );
    // `$x` and `$` alone are text; a lone `$` before a quote is too.
    assert_eq!(literals("\"$a.b $ ${c}$\""), ["\"$a.b $ ${c}$\""]);
}

#[test]
fn slashy_or_divide() {
    // After a value `/` divides; where an operand is expected it opens a
    // slashy string.
    let src = "def a = x / 2 / y\ndef b = ~/}\\/{/\ndef c = (x) / 2 / 3\ndef d = l[0] / 2 / 3\ndef e = m.size() / 2 / k\ndef f = s =~ /a\"b/\ndef g = [/'/, /\"/]\ndef h = 1.5 / 2 / 3\ndef i = this / 2 / 3\ndef j = x++ / 2 / 3\ndef k = \"s\" / 2 / 3\nreturn /r'/\nassert x ==~ /\\d+ ${y} '/\ncase /c\"/: break\n";
    assert_eq!(
        literals(src)
            .into_iter()
            .filter(|l| l.starts_with('/'))
            .collect::<Vec<_>>(),
        [
            "/}\\/{/",
            "/a\"b/",
            "/'/",
            "/\"/",
            "/r'/",
            "/\\d+ ${y} '/",
            "/c\"/"
        ]
    );
    assert_eq!(
        n(src),
        ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k"]
    );
    // At a line start a slashy string may open, as in Groovy.
    assert_eq!(literals("x = y\n/ab'c/.size()\n"), ["/ab'c/"]);
    // A slashy string never runs past its line: an unclosed one divides.
    assert_eq!(literals("x = (/ 2\n'a'\n"), ["2", "'a'"]);
    assert_eq!(n("def r = a ? /x\nclass B {}\n"), ["r", "B"]);
    // `/=` and `//` and `/*`.
    assert!(literals("x /= 2 // c /re/\ny = 1 /* /re/ */\n")
        .iter()
        .all(|l| l.len() == 1));
    // Interpolation in a slashy string, with a `/` inside it.
    assert_eq!(literals("p = /a${b / c}d/\n"), ["/a${b / c}d/"]);
}

#[test]
fn dollar_slashy() {
    let src = "def a = $/ a / b $/ $$ ${x + \"}\"} ' \" \n } /$\ndef b = 1\n";
    assert_eq!(
        literals(src),
        ["$/ a / b $/ $$ ${x + \"}\"} ' \" \n } /$", "1"]
    );
    assert_eq!(n(src), ["a", "b"]);
    // `$/` and `$$` are escapes.
    assert_eq!(literals("x = $/ a $/$ b $$ /$\n"), ["$/ a $/$ b $$ /$"]);
    // Unclosed, or after a value: plain tokens.
    assert_eq!(literals("x = $/ open\ny = 'a'\n"), ["'a'"]);
    assert_eq!(literals("x = a $/ b /$ 'c'\n"), ["'c'"]);
    assert!(!errors("x = $/ open\n"));
    assert_eq!(n("def x = $/ open\ndef y = 2\n"), ["x", "y"]);
}

#[test]
fn comments_and_shebang() {
    let src = "#!/usr/bin/env groovy\n// line ' \" {\n/* block\n ' \" { */\n/** doc */\nclass A {} // tail  \r\nx = 1 # no comment\n";
    assert_eq!(
        comments(src),
        [
            "#!/usr/bin/env groovy",
            "// line ' \" {",
            "/* block\n ' \" { */",
            "/** doc */",
            "// tail"
        ]
    );
    assert_eq!(n(src), ["A"]);
    // A `#!` only starts the file (after a BOM too).
    assert_eq!(comments("\u{feff}#!/bin/groovy\nx\n"), ["#!/bin/groovy"]);
    assert!(comments("x\n#!/bin/groovy\n").is_empty());
    // A lone CR ends a line comment.
    assert_eq!(comments("// a\rclass B {}"), ["// a"]);
    // An unclosed `/*` backs off to operators; later code keeps its symbols.
    assert!(!errors("/* open\nclass A {}\n"));
    assert_eq!(n("x = 1 /* open\nclass A {}\n"), ["A"]);
    assert!(comments("/* open /* more\n").is_empty());
}

#[test]
fn unclosed_quotes_back_off() {
    // A quote that does not close on its line is one punctuation token;
    // the file keeps its symbols.
    assert_eq!(n("def a = 'open\nclass B {}\n"), ["a", "B"]);
    assert_eq!(n("def a = \"open ${x}\nclass B {}\n"), ["a", "B"]);
    let out = run("x = 'open 'closed' y\nz = 'ok'\n");
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    // The first quote pairs with the second; the last one on the line is
    // left over, and the next line is unaffected.
    assert_eq!(lits, ["'open '", "'ok'"]);
    assert!(out
        .tokens
        .iter()
        .any(|t| t.text == "'" && t.class == TokenClass::Punctuation));
    // After one fails, no other quote of its kind opens on that line.
    let out = run("a = \"\\\" \\\" x 'y'\nb = \"z\"\n");
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(lits, ["'y'", "\"z\""]);
    assert!(!out.has_errors);
    // Only an unterminated triple-quoted string is an error.
    assert!(errors("x = '''open\nclass A {}\n"));
    assert!(errors("x = \"\"\"open ${y}\nclass A {}\n"));
    assert!(run("x = '''open\nclass A {}\n").symbols.is_empty());
    assert!(!errors("x = '''closed'''\n"));
}

#[test]
fn interpolations_back_off() {
    // An interpolation that does not close is text; the string still
    // closes at its quote.
    assert_eq!(literals("x = \"a ${b\"\ny = 'c'\n"), ["\"a ${b\"", "'c'"]);
    // Nested too deep: the innermost are text.
    let mut deep = String::new();
    for _ in 0..40 {
        deep.push_str("\"${");
    }
    deep.push('1');
    for _ in 0..40 {
        deep.push_str("}\"");
    }
    let src = format!("def a = {deep}\nclass B {{}}\n");
    let out = run(&src);
    assert!(!out.has_errors);
    assert!(out.symbols.iter().any(|s| s.name == "B"));
    // Just inside the limit, the whole is one literal.
    let mut ok = String::new();
    for _ in 0..lex::MAX_TEMPLATE_DEPTH {
        ok.push_str("\"${");
    }
    ok.push_str("\"}{\"");
    for _ in 0..lex::MAX_TEMPLATE_DEPTH {
        ok.push_str("}\"");
    }
    assert_eq!(literals(&format!("x = {ok}\n")), [ok.clone()]);
    // One more level, and the innermost `${` is text: its `"` closes the
    // string before it.
    let over = format!("\"${{{ok}}}\"");
    assert_ne!(literals(&format!("x = {over}\n")), [over]);
    // An interpolation longer than the window is text.
    let long = format!("\"${{ {} }}\"", "a ".repeat(lex::TEMPLATE_WINDOW));
    assert_eq!(
        literals(&format!("x = {long}\ny = 'z'\n")),
        [long, "'z'".into()]
    );
    let unclosed = format!("x = \"${{ {} \"\ny = \"${{1}}\"\nz = 'q'\n", "'".repeat(9));
    // After a failure, `${` is text up to the end of its window.
    assert_eq!(
        literals(&unclosed),
        [
            format!("\"${{ {} \"", "'".repeat(9)),
            "\"${1}\"".to_string(),
            "'q'".to_string()
        ]
    );
}

#[test]
fn tricky_but_valid() {
    let cases: &[(&str, &[&str])] = &[
        ("class A { }", &["A"]),
        ("class A{}", &["A"]),
        ("class A\n{\n}\n", &["A"]),
        ("class A {} class B {}", &["A", "B"]),
        ("class A { def x = '}' }\nclass B {}", &["A", "x", "B"]),
        ("class A { def x = \"}\" }\nclass B {}", &["A", "x", "B"]),
        ("class A { def x = \"${'}'}\" }\nclass B {}", &["A", "x", "B"]),
        ("class A { def x = ~/}/ }\nclass B {}", &["A", "x", "B"]),
        ("class A { def x = '''}\n}''' }\nclass B {}", &["A", "x", "B"]),
        ("class A { def x = $/ } /$ }\nclass B {}", &["A", "x", "B"]),
        ("class A { /* } */ def x }\nclass B {}", &["A", "x", "B"]),
        ("class A { // }\n def x }\nclass B {}", &["A", "x", "B"]),
        ("class A { def m() { \"${ { -> '}' }() }\" } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { x / 2 } def n() { y / 3 } }", &["A", "m", "n"]),
        ("class A { def m() { a[0] / 2 + '}'.size() / 3 } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { s.split(/}/) } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { s ==~ /\\}/ } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { s.replaceAll(/\"/, '') } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { [a: /x'/, b: 1 / 2] } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { return /'/ } }\nclass B {}", &["A", "m", "B"]),
        ("class A {\n  def m() {\n    if (a) { } else { }\n  }\n}\nclass B {}", &["A", "m", "B"]),
        ("class A { static { init() } { more() } def x }", &["A", "x"]),
        ("@Canonical class A { String s }", &["A", "s"]),
        ("@SuppressWarnings(['a', 'b'])\n@Foo(x = { 1 })\nclass A { }", &["A"]),
        ("class A { @Delegate List l; @Lazy(soft = true) def v = { 1 }() }", &["A", "l", "v"]),
        ("class A {\n  @Override\n  @Deprecated\n  String toString() { 'a' }\n}", &["A", "toString"]),
        ("class A<T> extends B<T>\n    implements C,\n               D {\n  T t\n}", &["A", "t"]),
        ("class A { Map<String, List<Map<String, Integer>>> deep = [:] }", &["A", "deep"]),
        ("class A { int[] xs; String[][] grid }", &["A", "xs", "grid"]),
        ("class A { def call(String... args) { } }", &["A", "call"]),
        ("class A { def m(Map opts = [:], Closure c = { }) { } }", &["A", "m"]),
        ("class A { def m(@Named String a, final int b) { } }", &["A", "m"]),
        ("class A { def getX() { x } void setX(v) { x = v } }", &["A", "getX", "setX"]),
        ("class A { final x = 1, y = 2 }", &["A", "x"]),
        ("class Ünï { def größe }", &["Ünï", "größe"]),
        ("class A { def $dollar; def _under }", &["A", "$dollar", "_under"]),
        ("class P { Navigator $(String s) { find(s) } def $ = 1; def a$b }", &["P", "$", "$", "a$b"]),
        ("class A {\n  def \"spock style: adds #a and #b\"() {\n    expect:\n    a + b == c\n    where:\n    a | b || c\n    1 | 2 || 3\n  }\n}", &["A", "spock style: adds #a and #b"]),
        ("class A {\n  void 'test \\'quoted\\' name'() { }\n}", &["A", "test \\'quoted\\' name"]),
        ("class A extends spock.lang.Specification {\n  def setup() { }\n  def cleanupSpec() { }\n}", &["A", "setup", "cleanupSpec"]),
        ("def a = 1; def b = 2; class C {}", &["a", "b", "C"]),
        ("import static a.B.c\nimport a.b.*\ndef f() { }", &["f"]),
        ("if (x) {\n  def hidden = 1\n} else {\n  class Hidden {}\n}\ndef shown = 2", &["shown"]),
        ("list.each { def inner = it }\ndef outer = 1", &["outer"]),
        ("def c = { a, b -> a + b }\ndef d = c.curry(1)", &["c", "d"]),
        ("def m = [a: 1,\n  b: 2]\ndef k = m.a", &["m", "k"]),
        ("def s = cond ? 'a' :\n  'b'\ndef t = 1", &["s", "t"]),
        ("def s = foo\n  ?: bar\ndef t = 1", &["s", "t"]),
        ("def s = a &&\n  b\ndef t = 1", &["s", "t"]),
        ("def r = (1..10).collect { it * 2 }\ndef t = 1..<5", &["r", "t"]),
        ("def v = x as String\ndef w = y instanceof\n  Foo", &["v", "w"]),
        ("def n = new Foo(1) {\n  def anon() { }\n}\ndef t = 1", &["n", "t"]),
        ("class A { def m() { new Runnable() { void run() { } } } }\nclass B {}", &["A", "m", "B"]),
        ("class A { String s = \"\"\"\n  } ${ x } {\n\"\"\"\n def t }", &["A", "s", "t"]),
        ("class A {\n  def m() {\n    def r = a /b/ c\n    '}'\n  }\n}\nclass B {}", &["A", "m", "B"]),
        ("class A { public static void main(String[] args) { println \"hi\" } }", &["A", "main"]),
        ("interface A { def m(); String n(int a); default void d() { } }", &["A", "m", "n", "d"]),
        ("trait T { abstract String name(); private int secret = 1 }", &["T", "name", "secret"]),
        ("@interface A { String[] value() default []; Class type() }", &["A", "value", "type"]),
        ("sealed interface S permits A, B { }\nfinal class A implements S { }", &["S", "A"]),
        ("class A { def m() { label: for (x in y) { continue label } } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { \"a${b}c${d}e\" + 'f' + /g/ + $/h/$ } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { x = y /*c*/ / 2 /*d*/ / z } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { \"\\${not}\" + '\\\\' } }\nclass B {}", &["A", "m", "B"]),
        ("class A { def m() { \"\"\"${x}\"\"\" + \"\"\"\"q\" \"\"\" } }\nclass B {}", &["A", "m", "B"]),
        ("\u{feff}class A {\r\n  def x\r\n  def m() {\r\n  }\r\n}\r\n", &["A", "x", "m"]),
        ("class A {\u{a0}def x\u{3000}}\nclass B\u{2028}{ }", &["A", "x", "B"]),
    ];
    assert!(cases.len() >= 60);
    for (src, want) in cases {
        assert_eq!(n(src), want.to_vec(), "{src}");
        // The Gradle extractor agrees where there are no tasks.
        assert_eq!(gn(src), want.to_vec(), "{src}");
    }
}

#[test]
fn look_alikes_give_no_junk() {
    // A `.gradle` file that is really Kotlin DSL.
    let kts = "import org.gradle.api.tasks.Copy\n\nplugins {\n    kotlin(\"jvm\") version \"1.9.0\"\n    `java-library`\n}\n\nval ktorVersion: String by project\nval extra = \"x${1}\"\nfun helper(a: Int): Int = a + 1\n\ntasks.register<Copy>(\"copyKt\") {\n    from(\"src\")\n}\n\ntasks.withType<Test>().configureEach {\n    useJUnitPlatform()\n}\n\ndependencies {\n    implementation(\"io.ktor:ktor:$ktorVersion\")\n}\n";
    let out = run_with(kts, true);
    assert!(!out.has_errors);
    assert!(out.symbols.is_empty(), "{:?}", out.symbols);
    // A Jenkinsfile-like DSL script.
    let jenkins = "pipeline {\n    agent any\n    environment {\n        FOO = 'bar'\n    }\n    stages {\n        stage('Build') {\n            steps {\n                sh 'make'\n                script {\n                    def x = readFile 'a'\n                    String y = x\n                }\n            }\n        }\n    }\n    post { always { echo \"done ${env.FOO}\" } }\n}\n";
    for gradle in [false, true] {
        let out = run_with(jenkins, gradle);
        assert!(!out.has_errors);
        assert!(out.symbols.is_empty(), "{:?}", out.symbols);
    }
    // A source template: `${name}` is no name.
    let template = "package ${packageName}\n\nclass ${className} extends Base {\n    def index() { }\n    void \"test ${x}\"() { }\n}\n";
    for gradle in [false, true] {
        let out = run_with(template, gradle);
        assert!(!out.has_errors);
        assert!(out.symbols.is_empty(), "{:?}", out.symbols);
    }
    // Prose, a properties file, JSON.
    for src in [
        "This is not Groovy. It's a note: don't parse \"me\n",
        "key = value\nother.key = 'x'\n# comment\n",
        "{ \"a\": [1, 2, {\"b\": null}], \"c\": \"d\" }\n",
        "<html><body class=\"x\">task a</body></html>\n",
    ] {
        for gradle in [false, true] {
            let out = run_with(src, gradle);
            assert!(!out.has_errors, "{src}");
            assert!(out.symbols.is_empty(), "{src}: {:?}", out.symbols);
        }
    }
    // The settings script and dependency blocks of a build declare nothing.
    let settings = "rootProject.name = 'demo'\ninclude ':app', ':lib'\nproject(':lib').projectDir = file('x')\nandroid {\n    compileSdkVersion 33\n    defaultConfig { minSdkVersion 21 }\n    buildTypes { release { minifyEnabled false } }\n}\next {\n    kotlinVersion = '1.9'\n}\napply plugin: 'java'\napply from: \"$rootDir/x.gradle\"\n";
    assert!(gn(settings).is_empty());
}

#[test]
fn broken_structure() {
    // Unbalanced brackets never set has_errors; symbols before them stay.
    assert_eq!(n("class A { def x }\n}\nclass B {}\n"), ["A", "x", "B"]);
    assert_eq!(n("class A { def x }\n) ] }\nclass B {}\n"), ["A", "x", "B"]);
    // A class that never closes runs to the end, with its members.
    let s = syms("class A {\n  def x\n  def m() { }\n");
    assert_eq!(names(&s), ["A", "x", "m"]);
    assert_eq!(s[0].3, "class A {\n  def x\n  def m() { }");
    // A method whose body never closes is no method; the class neither
    // closes, so what follows is read as its members.
    assert_eq!(n("class A {\n  def m() {\n  def y\n"), ["A", "y"]);
    assert!(!errors("class A { ( [ { \n"));
}

#[test]
fn keywords_are_marked() {
    let out = run("class A { def m() { return x.class instanceof Foo ? this : null } }");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["class", "def", "return", "instanceof", "this", "null"]);
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = format!(
        "{}{}",
        "class A { def x\n".repeat(200_000),
        "}\n".repeat(200_000)
    );
    let blocks = format!(
        "{}{}",
        "b { task t\n".repeat(200_000),
        "}\n".repeat(200_000)
    );
    let h = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            (
                GroovyExtractor.extract(&deep).symbols.len(),
                GradleExtractor.extract(&blocks).symbols.len(),
            )
        })
        .unwrap();
    let (types, tasks) = h.join().unwrap();
    assert!(types <= 2 * MAX_DEPTH, "{types}");
    assert!(tasks <= MAX_DEPTH, "{tasks}");
}

/// Extracts `src` (as Gradle, which does everything Groovy does and
/// more) on its own thread and returns how long it took, failing after
/// 20 s: a quadratic regression (minutes on 1 MB in a debug build) then
/// fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let t = std::time::Instant::now();
            GradleExtractor.extract(&src);
            let _ = tx.send(t.elapsed());
        })
        .unwrap();
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("extraction took over 20 s: {label:?}"))
}

/// The shapes of [`pathological_inputs_are_linear`].
fn pathological_shapes() -> Vec<String> {
    let mut v: Vec<String> = [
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
        "\\",
        "\"\\",
        "'\\",
        "\"\"\"",
        "'''",
        "\"\"\"a\"\"\" ",
        "/",
        "/ ",
        "( /",
        "= /a",
        "( /\n",
        "\\/",
        "= /\\/",
        "/*",
        "/* ",
        "*/",
        "//",
        "//\n",
        "$",
        "$/",
        "= $/",
        "= $/ /$",
        "/$",
        "${",
        "\"${",
        "\"${\"",
        "\"${\n",
        "\"${}",
        "\"${/*}",
        "\"${'}",
        "\"${/a}",
        "\"${$/}\"",
        "\"${'''}",
        "\"\"\"${",
        "/${",
        "= /${",
        "= /${/*}",
        "= /a/ ",
        "= /${a}/ ",
        "#!",
        "@",
        "@A\n",
        "@A(",
        "@A.",
        "@interface ",
        "@interface A {",
        "def ",
        "def\n",
        "def def\n",
        "def x\n",
        "def x = ",
        "def f(",
        "def f() {",
        "def f()\n",
        "def \"s\"(",
        "public ",
        "public\n",
        "static final\n",
        "class ",
        "class\n",
        "class A ",
        "class A\n",
        "class A {",
        "class A extends ",
        "class A<",
        "enum E {",
        "enum E { A,",
        "enum E { A(",
        "interface I {\n",
        "trait T {",
        "record R(",
        "package a.b\n",
        "package ",
        "import a\n",
        "A<",
        "A<\n",
        "A<B>\n",
        "A<B> c\n",
        "A b\n",
        "A b(",
        "A b(c)\n",
        "A b(c) {",
        "A b = ",
        "a.b.c ",
        "a.\n",
        "a,\n",
        "a =\n",
        "a +\n",
        "a++\n",
        "x throws ",
        "A b() throws C,",
        "task ",
        "task\n",
        "task task\n",
        "task a\n",
        "task a {",
        "task a(",
        "task (",
        "task(name:",
        "task 'a'\n",
        "task a <<",
        "task a,",
        "tasks.",
        "tasks.register",
        "tasks.register(",
        "tasks.register('a')\n",
        "tasks.register('a') {",
        "tasks.create(name:",
        "tasks.register(a,",
        "def t = tasks.register('a')\n",
        "def t = tasks.register(",
        ";",
        ";def ",
        "\u{a0}",
        "\r",
        "é",
        "\u{feff}",
        "\u{2028}",
        "\u{3000}",
        "\u{85}",
        "\r\n",
        "\n",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    // Shapes that are long by construction.
    v.push(format!("x = \"{}", "${ ".repeat(400_000)));
    v.push(format!("x = \"\"\"{}", "${ \"".repeat(300_000)));
    v.push(format!("x = \"\"\"{}", "${ \"\"\"".repeat(200_000)));
    v.push(format!("x = {}", "\"${".repeat(400_000)));
    v.push(format!("x = {}\n", "( /".repeat(400_000)));
    v.push(format!("x = {}\n", "$/ ".repeat(400_000)));
    v.push(format!("x = {}\n", "= $/ ${".repeat(200_000)));
    v.push(format!("{}x", "@A\n".repeat(300_000)));
    v.push(format!("{}x", "@A(1)\n".repeat(200_000)));
    v.push(format!("{}x", "public\n".repeat(200_000)));
    v.push(format!("{}x", "public ".repeat(200_000)));
    v.push(format!("class A {}", "extends B, ".repeat(150_000)));
    v.push(format!("def f() throws {}", "A, ".repeat(400_000)));
    v.push(format!("A<{}", "B<".repeat(600_000)));
    v.push(format!("A<{}> x", "B, ".repeat(400_000)));
    v.push(format!("def f({}) {{ }}", "a, ".repeat(400_000)));
    v.push(format!("A f({}) {{ }}", "a, ".repeat(400_000)));
    v.push(format!("A f({}) x", "a, ".repeat(400_000)));
    v.push(format!("task a({}", "name: ".repeat(200_000)));
    v.push(format!("task({})", "x: 1, ".repeat(200_000)));
    v.push(format!("tasks.register({})", "x: 1, ".repeat(200_000)));
    v.push(format!("enum E {{ {} }}", "A, ".repeat(400_000)));
    v.push(format!("enum E {{ {} }}", "@A ".repeat(400_000)));
    v.push(format!("def x = a{}\n", " +\n b".repeat(250_000)));
    v.push(format!("def x = a{}\n", "\n .b".repeat(250_000)));
    v.push("class A { def m() { s =~ /a}/ ; \"${x}\" } } ".repeat(25_000));
    v.push("\"${a}\" ".repeat(150_000));
    v.push("\"${\"${\"${a}\"}\"}\" ".repeat(60_000));
    v.push("x = \"${/*}\" ".repeat(100_000));
    v.push("x = \"${/a}\" ".repeat(100_000));
    v.push("x = \"${'}\" ".repeat(100_000));
    v.push("x = \"${\"}\" ".repeat(100_000));
    v.push("x = \"${$/}\" ".repeat(100_000));
    v.push("x = \"\"\"${\n/*}\"\"\"\n".repeat(80_000));
    v.push("x = \"\"\"${\n= /a}\"\"\"\n".repeat(80_000));
    v.push("x = \"\"\"${\n'}\"\"\"\n".repeat(80_000));
    v.push("x = \"\"\"${\n= $/}\"\"\"\n".repeat(80_000));
    v
}

/// Pathological shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn pathological_inputs_are_linear() {
    for shape in pathological_shapes() {
        let src = if shape.len() >= 1_000_000 {
            shape
        } else {
            shape.repeat(1_048_576 / shape.len() + 1)
        };
        let label: String = src.chars().take(24).collect();
        let took = bounded(src);
        assert!(
            took < std::time::Duration::from_secs(5),
            "{label:?}: {took:?}"
        );
    }
    let members: String = (0..100_000)
        .map(|i| format!("  def f{i}() {{ }}\n"))
        .collect();
    let s = GroovyExtractor
        .extract(&format!("class A {{\n{members}}}\n"))
        .symbols;
    assert_eq!(s.len(), 100_001);
    let tasks: String = (0..100_000).map(|i| format!("task t{i} {{ }}\n")).collect();
    assert_eq!(GradleExtractor.extract(&tasks).symbols.len(), 100_000);
}

/// Prints the time each pathological shape takes at 1, 2, 4 and 16 MB
/// (run with `--release -- --ignored --nocapture timing`): each doubling
/// should take about twice as long, and 16 MB about four times 4 MB (a
/// quadratic term with a small constant shows there first).
#[test]
#[ignore]
fn timing() {
    for shape in pathological_shapes() {
        if shape.len() >= 1_000_000 {
            continue;
        }
        let t: Vec<f64> = [1usize, 2, 4, 16]
            .iter()
            .map(|mb| {
                let src = shape.repeat(mb * 1_048_576 / shape.len() + 1);
                bounded(src).as_secs_f64() * 1000.0
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.1} x{:.1} x{:.1}  {:?}",
            t[0],
            t[1],
            t[2],
            t[3],
            t[1] / t[0].max(0.01),
            t[2] / t[1].max(0.01),
            t[3] / t[2].max(0.01),
            shape.chars().take(30).collect::<String>()
        );
    }
}

/// Documented limits of the Gradle task forms.
#[test]
fn gradle_task_limits() {
    // The block of `doFirst` on the next line: no task.
    assert_eq!(names(&gsyms("task g doFirst\n{\n}\n")), [""; 0]);
    // A call chained on the task's block is outside the span.
    let s = gsyms("task h(type: X) { }.doLast { }\n");
    assert_eq!(find(&s, "h").3, "task h(type: X) { }");
}

/// Forms found by QA of #447 (each fails under a mutant of its rule).
#[test]
fn qa_retest_forms() {
    let none = [""; 0];
    // No task in a type's body.
    assert_eq!(
        names(&gsyms(
            "class Holder {\n    tasks.register(\"inClassBody\")\n    x = task inClassAssigned { }\n}"
        )),
        ["Holder"]
    );
    // `&` in a type parameter's bounds.
    assert_eq!(
        n("interface I {\n    <T extends A & B> T both(T t)\n}"),
        ["I", "both"]
    );
    // `> =` is no `>=`; `non -sealed` is not `non-sealed`.
    assert_eq!(names(&gsyms("a > = task viaGap { }")), ["viaGap"]);
    assert_eq!(names(&gsyms("a >= task noGap { }")), none);
    assert_eq!(n("non -sealed class Gap {}"), none);
    assert_eq!(n("non-sealed class NoGap {}"), ["NoGap"]);
    // A generic constructor, in a type's body only.
    let s = syms("class Box {\n  <T> Box(T t) { }\n  <T> Other(T t) { }\n}");
    assert_eq!(names(&s), ["Box", "Box"]);
    assert_eq!(s[1].3, "<T> Box(T t) { }");
    assert_eq!(n("<T> Box(T t) { }"), none);
    // A split header in a script needs a parameter list: `bar(1) { }` is
    // a call after the variable `Foo`.
    assert_eq!(n("final Foo\nbar(1) { }"), ["Foo"]);
    assert_eq!(n("final Foo\nbar(x + 1) { }"), ["Foo"]);
    assert_eq!(n("final Foo\nbar() { }"), ["bar"]);
    assert_eq!(n("final Foo\nbar(String a, int b = 1) { }"), ["bar"]);
    assert_eq!(n("class A {\n  final Foo\n  bar(1) { }\n}"), ["A", "bar"]);
    // A dotted word after `task` names no task.
    assert_eq!(names(&gsyms("task ee.ff { }")), none);
    assert_eq!(names(&gsyms("task c(type: Copy).doLast { }")), ["c"]);
}

/// Shapes of the review fixes of #447, at >= 1 MB in the bounded test below
/// and at 1, 2, 4 and 8 MB in `review_shapes_timing`.
const REVIEW_SHAPES: &[&str] = &[
    "<T> ",
    "<T> T ",
    "<T> T f",
    "<T> T f(",
    "<A<",
    "<T, ",
    "<T>\n",
    "public\nString\n",
    "public\n",
    "public <T> T\n",
    "throws A, ",
    "void f() throws A\n",
    "void f() throws ",
    "task a doLast ",
    "task a doLast {",
    "x = task ",
    "x = task a { }\n",
    "non-sealed ",
    "non-",
    "boolean flag\n",
    "class A { <T> T f() { }\n",
];

/// The review shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn review_shapes_are_linear() {
    for shape in REVIEW_SHAPES {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        let took = bounded(src);
        assert!(
            took < std::time::Duration::from_secs(5),
            "{shape:?}: {took:?}"
        );
    }
}

/// Prints the time each review shape takes at 1, 2, 4 and 8 MB (run with
/// `--release -- --ignored --nocapture review_shapes_timing`): each
/// doubling should take about twice as long.
#[test]
#[ignore]
fn review_shapes_timing() {
    for shape in REVIEW_SHAPES {
        let t: Vec<f64> = [1usize, 2, 4, 8]
            .iter()
            .map(|mb| {
                let src = shape.repeat(mb * 1_048_576 / shape.len() + 1);
                (0..3)
                    .map(|_| bounded(src.clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.2} x{:.2} x{:.2}  {shape:?}",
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

/// One long run inside a declaration: `(before, repeated, after)`.
const REVIEW_RUNS: &[(&str, &str, &str)] = &[
    ("<T", ", T", "> T f() { }"),
    ("public <T", "<A", "> T f() { }"),
    ("void f() throws ", "A, ", "B { }"),
    ("void f() throws ", "a.", "B { }"),
    ("public\n", "String\n", "f() { }"),
    ("public ", "\n", "String f() { }"),
    ("task a ", "doLast ", "{ }"),
    ("x = ", "task ", "a { }"),
    ("", "non-sealed ", "class A { }"),
    ("class A { ", "<T> ", "T f() { } }"),
];

fn review_run(bytes: usize, (before, unit, after): (&str, &str, &str)) -> String {
    format!("{before}{}{after}", unit.repeat(bytes / unit.len() + 1))
}

/// A long run inside one declaration stays linear: >= 1 MB each, well
/// under 5 s.
#[test]
fn review_runs_are_linear() {
    for &run in REVIEW_RUNS {
        let took = bounded(review_run(1_048_576, run));
        assert!(
            took < std::time::Duration::from_secs(5),
            "{run:?}: {took:?}"
        );
    }
}

/// As `review_shapes_timing`, for the runs (`review_runs_timing`).
#[test]
#[ignore]
fn review_runs_timing() {
    for &run in REVIEW_RUNS {
        let t: Vec<f64> = [1usize, 2, 4, 8]
            .iter()
            .map(|mb| {
                let src = review_run(mb * 1_048_576, run);
                (0..3)
                    .map(|_| bounded(src.clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.2} x{:.2} x{:.2}  {run:?}",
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

#[test]
fn metadata() {
    assert_eq!(GroovyExtractor.language(), "groovy");
    assert_eq!(GroovyExtractor.extensions(), ["groovy", "gvy"]);
    assert!(GroovyExtractor.version().starts_with("groovy-scan-1+tok"));
    assert_eq!(GradleExtractor.language(), "gradle");
    assert_eq!(GradleExtractor.extensions(), ["gradle"]);
    assert!(GradleExtractor.version().starts_with("gradle-scan-1+tok"));
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

fn check_both(src: &str) {
    check(src, &GroovyExtractor.extract(src));
    check(src, &GradleExtractor.extract(src));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!~|&%?^.,:+\\\\\\- \t\n\rré名\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check_both(&src);
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(package a.b|class A |interface I |trait T |enum E |@interface N |record R\\(int x\\) |extends B |implements C, D |\\{|\\}|def |def f\\(a, b = 1\\) |String g\\(int x\\) |void |static |final |private |abstract |@Ann |@Ann\\(1\\) |x = 1|int y|List<String> z|A, B\\(1\\), C|;|task t |task\\('u'\\) |task v\\(type: X\\) |tasks.register\\('w'\\) |tasks.create\\(name: 'q'\\) |def \"spec name\"\\(\\) |throws E |<T> |\"s \\$\\{a\\} t\"|\"\\$\\{|\"\"\"|'''|'|\"|/re/|= /x'/|/|\\$/|/\\$|\\$\\{|/\\*|\\*/|//c|#!|\\\\|->|<<|\\(|\\)|\\[|\\]|,|\\.|:|\\?|\\+\\+|=|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check_both(&src);
    }

    /// The fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(which in 0usize..2, at in 0usize..2400, noise in "[{}()\\[\\]<>;=\"'`$#/*@!|&%?.,\\\\\t\n\r\u{feff}\u{a0}\u{2028}é:-]{0,4}") {
        let mut src = [SHAPES, BUILD][which].to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check_both(&src);
    }

    /// The fixtures cut anywhere, and with a span removed.
    #[test]
    fn fixture_cuts(which in 0usize..2, a in 0usize..2400, len in 0usize..40) {
        let full = [SHAPES, BUILD][which];
        let mut a = a.min(full.len());
        while !full.is_char_boundary(a) { a -= 1; }
        let mut b = (a + len).min(full.len());
        while !full.is_char_boundary(b) { b -= 1; }
        check_both(&full[..a]);
        check_both(&format!("{}{}", &full[..a], &full[b..]));
    }
}
