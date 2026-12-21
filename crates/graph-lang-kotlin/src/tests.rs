use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/Shapes.kt");

fn run(src: &str) -> Extraction {
    let out = KotlinExtractor.extract(src);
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
            ("com.example.shapes", Module, "package"),
            ("Shape", Type, "sealed interface"),
            ("area", Variable, "val"),
            ("describe", Method, "fun"),
            ("Circle", Type, "data class"),
            ("radius", Variable, "val"),
            ("label", Variable, "var"),
            ("area", Variable, "val"),
            ("Circle", Method, "constructor"),
            ("Companion", Type, "companion object"),
            ("UNIT", Constant, "const val"),
            ("unit", Method, "fun"),
            ("Rect", Type, "class"),
            ("w", Variable, "val"),
            ("h", Variable, "val"),
            ("area", Variable, "val"),
            ("Corner", Type, "inner class"),
            ("x", Variable, "val"),
            ("Color", Type, "enum class"),
            ("rgb", Variable, "val"),
            ("RED", Constant, "enum entry"),
            ("GREEN", Constant, "enum entry"),
            ("BLUE", Constant, "enum entry"),
            ("label", Method, "fun"),
            ("Registry", Type, "object"),
            ("shapes", Variable, "val"),
            ("register", Method, "fun"),
            ("Visitor", Type, "fun interface"),
            ("visit", Method, "fun"),
            ("ShapeList", Type, "typealias"),
            ("diagonal", Method, "fun"),
            ("second", Variable, "val"),
            ("area of all", Function, "fun"),
            ("Meters", Type, "value class"),
            ("value", Variable, "val"),
            ("Marker", Type, "annotation class"),
            ("reason", Variable, "val"),
        ]
    );
    let shape = &find(&s, "Shape").3;
    assert!(shape.starts_with("sealed interface Shape {") && shape.ends_with('}'));
    assert_eq!(
        find(&s, "describe").3,
        "fun describe(): String = \"${this::class.simpleName} with area ${\"%.2f\".format(area)}\""
    );
    assert_eq!(find(&s, "radius").3, "val radius: Double");
    assert_eq!(find(&s, "label").3, "private var label: String = \"c\"");
    let circle = s.iter().find(|x| x.2 == "constructor").unwrap();
    assert_eq!(
        circle.3,
        "constructor(diameter: Int) : this(diameter / 2.0)"
    );
    assert_eq!(find(&s, "UNIT").3, "const val UNIT = 1.0");
    let rect = &find(&s, "Rect").3;
    assert!(
        rect.starts_with("class Rect @Inject constructor(\n"),
        "{rect}"
    );
    assert_eq!(find(&s, "RED").3, "RED(0xFF0000)");
    let green = &find(&s, "GREEN").3;
    assert!(green.starts_with("GREEN(0x00FF00) {") && green.ends_with('}'));
    assert_eq!(find(&s, "BLUE").3, "BLUE(0x0000FF)");
    assert_eq!(
        find(&s, "diagonal").3,
        "fun Rect.diagonal(): Double = kotlin.math.sqrt(w * w + h * h)"
    );
    assert_eq!(owner_of(SHAPES, "diagonal").as_deref(), Some("Rect"));
    assert_eq!(owner_of(SHAPES, "second").as_deref(), Some("List"));
    assert_eq!(owner_of(SHAPES, "describe"), None);
    let all = &find(&s, "area of all").3;
    assert!(all.starts_with("fun `area of all`(") && all.ends_with('}'));
    assert_eq!(
        find(&s, "Meters").3,
        "@JvmInline\nvalue class Meters(val value: Double)"
    );
    // The package spans the rest of the file; the file annotation is not in it.
    let pkg = &s[0].3;
    assert!(
        pkg.starts_with("package com.example.shapes\n") && SHAPES.ends_with(&format!("{pkg}\n"))
    );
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
        class("/** A shape. /* nested */ still a comment { */"),
        [Comment]
    );
    assert_eq!(
        class("\"${this::class.simpleName} with area ${\"%.2f\".format(area)}\""),
        [Literal]
    );
    assert_eq!(class("\"negative ${'$'}w: ${w}\""), [Literal]);
    assert_eq!(
        class("\"\"\"{ \"a\": \"${shapes.size}\" }\"\"\""),
        [Literal]
    );
    assert_eq!(class("`area of all`"), [Identifier]);
    assert!(class("class").iter().all(|c| *c == Keyword));
    assert!(class("fun").iter().all(|c| *c == Keyword));
    assert!(class("data").iter().all(|c| *c == Identifier));
    // Char literals, including quotes and braces.
    let out = run("val a = '\"'; val b = '{'; val c = '\\''; val d = '\\u0041'; val e = 'é'");
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(lits, ["'\"'", "'{'", "'\\''", "'\\u0041'", "'é'"]);
    assert_eq!(
        names(&syms("val a = '\"'; val b = '{'\nfun f() {}")),
        ["a", "b", "f"]
    );
}

/// The shared tokenizer splits these forms (which is why the crate lexes
/// them itself): a template holding quotes and braces, a nested comment.
#[test]
fn shared_tokenizer_would_split_templates_and_nested_comments() {
    use graph_core::tokenizer::tokenize_with;
    for src in [
        "\"${if (a) \"}\" else \"{\"}\"",
        "/* a /* b */ { */",
        "\"\"\"${\"\"\" } \"\"\"}\"\"\"",
    ] {
        let shared = tokenize_with(src, TokenizerOptions::SCALA);
        assert!(shared.len() > 1, "{src}");
        let (ours, error) = lex::tokenize(src);
        assert_eq!(ours.len(), 1, "{src}: {ours:?}");
        assert!(!error);
    }
}

#[test]
fn templates_and_raw_strings() {
    // Braces and quotes inside templates do not end the string.
    let src = "val a = \"x ${ m[\"}\"] } y\"\nval b = \"${ \"${ \"{\" }\" }\"\nval c = \"\"\"\n  ${ \"\"\"}\"\"\" }\n  \"\"\"\nfun f() {}";
    assert_eq!(names(&syms(src)), ["a", "b", "c", "f"]);
    // Raw strings: no escapes, extra closing quotes are content.
    let s = syms("val a = \"\"\"C:\\\"\"\"\nval b = \"\"\"x\"\"\"\"\"\nval c = 1");
    assert_eq!(names(&s), ["a", "b", "c"]);
    assert_eq!(find(&s, "b").3, "val b = \"\"\"x\"\"\"\"\"");
    let lits = |src: &str| -> Vec<String> {
        lex::tokenize(src)
            .0
            .into_iter()
            .filter(|t| t.class == TokenClass::Literal)
            .map(|t| t.text)
            .collect()
    };
    assert_eq!(lits("val b = \"\"\"x\"\"\"\"\""), ["\"\"\"x\"\"\"\"\""]);
    // An unterminated one-line string ends at its line break.
    assert_eq!(lits("val a = \"open\nval b = \"x\""), ["\"open", "\"x\""]);
    // In a multi-dollar string, `${` with fewer dollars is text, even
    // holding a quote.
    let s = syms("val a = $$\"\"\"${ \" \"\"\"\nval b = 1");
    assert_eq!(names(&s), ["a", "b"]);
    // Multi-dollar strings: `${` is text, `$${` a template.
    let s = syms("val a = $$\"\"\"{ \"$schema\": \"${x}\" $${ \"}\" } }\"\"\"\nval b = 2");
    assert_eq!(names(&s), ["a", "b"]);
    // A template may span lines (a lambda inside it).
    let s = syms("val a = \"${list.joinToString {\n    it.name\n}}\"\nval b = 2");
    assert_eq!(names(&s), ["a", "b"]);
    // Line comments and nested block comments inside templates.
    let s = syms("val a = \"${ x // \" }\n}\"\nval b = \"${ /* \" /* } */ */ y }\"\nval c = 1");
    assert_eq!(names(&s), ["a", "b", "c"]);
    // `$` runs and lone dollars are text.
    assert_eq!(names(&syms("val a = \"$$$ $ $x\"\nval b = 1")), ["a", "b"]);
}

#[test]
fn class_forms() {
    use SymbolKind::*;
    let s = syms(
        "abstract class A<T : Comparable<T>>(val t: T) where T : Any { abstract fun f(): T }\nopen class B : A<Int>(1), Runnable by r\nsealed class C\nexpect class D\nactual class E\ndata object F\nobject G : H() {}\ninterface I<in T> { fun i() }\nprivate inline class J(val v: Int)\nclass K private constructor(private val k: Int, n: Int, vararg val rest: String)\n",
    );
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("t", Variable, "val"),
            ("f", Method, "fun"),
            ("B", Type, "class"),
            ("C", Type, "sealed class"),
            ("D", Type, "class"),
            ("E", Type, "class"),
            ("F", Type, "data object"),
            ("G", Type, "object"),
            ("I", Type, "interface"),
            ("i", Method, "fun"),
            ("J", Type, "value class"),
            ("v", Variable, "val"),
            ("K", Type, "class"),
            ("k", Variable, "val"),
            ("rest", Variable, "val"),
        ]
    );
    assert_eq!(find(&s, "k").3, "private val k: Int");
    // Constructor parameters with generic types and defaults holding commas.
    let s = syms("class P(val m: Map<String, List<Int>> = mapOf(), val f: (Int, Int) -> Unit = { _, _ -> }, val g: Boolean = a < b, val h: Int)");
    assert_eq!(names(&s), ["P", "m", "f", "g", "h"]);
    assert_eq!(find(&s, "m").3, "val m: Map<String, List<Int>> = mapOf()");
    // A named companion, a companion with supertypes, nested types.
    let s = syms("class A { companion object Factory : F<A> { fun create() = A() } }\nclass B { companion object : F<B> }\nclass C { class D { object E { val x = 1 } } }");
    assert_eq!(
        names(&s),
        [
            "A",
            "Factory",
            "create",
            "B",
            "Companion",
            "C",
            "D",
            "E",
            "x"
        ]
    );
    // Secondary constructors are named by their class; `init` is skipped.
    let s = syms("class A {\n    init { val no = 1 }\n    constructor(a: Int) : this() { val no2 = 2 }\n    @Inject internal constructor()\n}");
    assert_eq!(names(&s), ["A", "A", "A"]);
    assert_eq!(s[2].3, "@Inject internal constructor()");
    // Allman braces still open the body.
    let s = syms("class A\n{\n    fun f()\n    {\n        val no = 1\n    }\n}\nval after = 1");
    assert_eq!(names(&s), ["A", "f", "after"]);
}

#[test]
fn functions_and_properties() {
    use SymbolKind::*;
    let s = syms("fun <T> List<T>.second(): T = this[1]\nfun Map.Entry<String, Int>.k() = key\nfun String?.orEmpty2() = this ?: \"\"\nfun ((Int) -> Unit).call() = this(1)\nsuspend inline fun <reified T : Any> load(): T = TODO()\ninfix fun Int.plus2(o: Int) = this + o\noperator fun Point.plus(o: Point) = Point(x + o.x)\nfun f() {\n    fun local() {}\n    class Local\n}\n");
    assert_eq!(
        triples(&s),
        [
            ("second", Method, "fun"),
            ("k", Method, "fun"),
            ("orEmpty2", Method, "fun"),
            ("call", Method, "fun"),
            ("load", Function, "fun"),
            ("plus2", Method, "fun"),
            ("plus", Method, "fun"),
            ("f", Function, "fun"),
        ]
    );
    // A receiver that is the function's own type parameter names no type.
    let src = "fun <T> T.ext() = 1\nfun <T : Any, reified R> R.ext2() = 1\nval <T> T.p: Int get() = 1\nfun <T : (Int) -> Unit, R> R.ext3() = 1\nfun <T> List<T>.ok() = 1";
    for n in ["ext", "ext2", "p", "ext3"] {
        assert_eq!(owner_of(src, n), None, "{n}");
    }
    assert_eq!(owner_of(src, "ok").as_deref(), Some("List"));
    assert_eq!(find(&syms(src), "ext").1, Method);
    let src = "fun <T> List<T>.second() = 1\nfun Map.Entry<K, V>.k() = 1\nfun String?.e() = 1\nfun ((Int) -> Unit).c() = 1\nfun d() = 1";
    assert_eq!(owner_of(src, "second").as_deref(), Some("List"));
    assert_eq!(owner_of(src, "k").as_deref(), Some("Entry"));
    assert_eq!(owner_of(src, "e").as_deref(), Some("String"));
    assert_eq!(owner_of(src, "c"), None);
    assert_eq!(owner_of(src, "d"), None);
    // Properties: typed, delegated, with accessors, lateinit, destructuring.
    let s = syms("val a: Int = 1\nvar b by lazy { 2 }\nvar c: String = \"\"\n    private set\nlateinit var d: String\nval (e, f) = pair\nval String.g: Int\n    get() = length\nconst val H = \"h\"\nvar i = 0; val j = 1");
    assert_eq!(names(&s), ["a", "b", "c", "d", "g", "H", "i", "j"]);
    assert_eq!(find(&s, "c").3, "var c: String = \"\"\n    private set");
    assert_eq!(find(&s, "g").3, "val String.g: Int\n    get() = length");
    assert_eq!(find(&s, "H").1, Constant);
    // Anonymous functions and lambdas are not symbols.
    assert!(syms("val a = fun(x: Int) = x\nfun (x: Int) {}")
        .iter()
        .all(|x| x.0 == "a"));
    // Expression bodies spanning lines; a body brace on the next line.
    let s = syms("fun f(): Int =\n    1 +\n        2\nfun g()\n{\n}\nfun h() = 3");
    assert_eq!(names(&s), ["f", "g", "h"]);
    assert_eq!(find(&s, "f").3, "fun f(): Int =\n    1 +\n        2");
    assert_eq!(find(&s, "g").3, "fun g()\n{\n}");
}

#[test]
fn annotations_and_modifiers() {
    let s = syms("@file:Suppress(\"x\")\n@Target(AnnotationTarget.CLASS)\n@Retention(AnnotationRetention.SOURCE)\nannotation class A\n@get:Rule val r = 1\n@field:[Inject Named(\"x\")] var f: F? = null\n@a.b.C<Int>(1) fun g() {}\n@[A B] class D\npublic open override suspend fun e() {}");
    assert_eq!(names(&s), ["A", "r", "f", "g", "D", "e"]);
    assert!(find(&s, "A")
        .3
        .starts_with("@Target(AnnotationTarget.CLASS)\n"));
    assert_eq!(find(&s, "r").3, "@get:Rule val r = 1");
    // Soft keywords used as names.
    let s = syms("val data = 1\nval value = 2\nfun open() {}\nval enum = 3\nclass X { val inner = 4; fun sealed() {} }");
    assert_eq!(
        names(&s),
        ["data", "value", "open", "enum", "X", "inner", "sealed"]
    );
    // Members and class literals are not declarations.
    let s = syms("val k = Foo::class\nval j = x.`class`\nfun f() = a.fun");
    assert_eq!(names(&s), ["k", "j", "f"]);
    let s = syms("Foo::class.isData\n          fun f() {}");
    assert_eq!(names(&s), ["f"]);
    // A context receiver is part of the declaration.
    let s = syms("context(Logger) fun a() {}\ncontext(db: Db)\nval b: Int get() = 1");
    assert_eq!(find(&s, "a").3, "context(Logger) fun a() {}");
    assert_eq!(find(&s, "b").3, "context(db: Db)\nval b: Int get() = 1");
}

/// Newer and unusual syntax keeps the file's other symbols.
#[test]
fn newer_syntax_keeps_symbols() {
    for (src, want) in [
        // Context receivers and parameters.
        ("context(Logger) fun a() {}\nfun z() {}", &["a", "z"][..]),
        ("context(log: Logger, db: Db)\nfun a() {}\nfun z() {}", &["a", "z"]),
        ("class C { context(Scope) val p: Int get() = 1 }\nfun z() {}", &["C", "p", "z"]),
        // Value classes, data objects, sealed interfaces, fun interfaces.
        ("@JvmInline value class V(val v: Int)\nfun z() {}", &["V", "v", "z"]),
        ("sealed interface S { data object A : S; data class B(val b: Int) : S }\nfun z() {}", &["S", "A", "B", "b", "z"]),
        // Definitely non-nullable types, underscores for type args.
        ("fun <T> a(x: T & Any) = foo<_>(x)\nfun z() {}", &["a", "z"]),
        // Guard conditions in when, multi-dollar strings.
        ("fun a(x: Any) = when (x) { is Int if x > 0 -> 1 else -> 0 }\nfun z() {}", &["a", "z"]),
        ("val a = $$\"$schema ${'$'} $${b}\"\nfun z() {}", &["a", "z"]),
        // Explicit backing fields, contracts, expect/actual.
        ("val city: StateFlow<String>\n    field = MutableStateFlow(\"\")\nfun z() {}", &["city", "z"]),
        ("expect fun platform(): String\nactual fun platform2() = \"jvm\"\nfun z() {}", &["platform", "platform2", "z"]),
        // Name-based destructuring and an unknown future keyword in a body.
        ("class C { someNewKeyword thing { x } fun f() {} }\nfun z() {}", &["C", "f", "z"]),
        ("(val a, val b) = p\nfun z() {}", &["z"]),
        // A Gradle script: calls, blocks and delegated properties.
        ("plugins {\n    kotlin(\"jvm\") version \"2.0.0\"\n}\nval ktorVersion: String by project\ndependencies {\n    implementation(\"io.ktor:ktor:$ktorVersion\")\n}\ntasks.register(\"x\") { doLast { println(\"x\") } }\nfun z() {}", &["ktorVersion", "z"]),
    ] {
        assert_eq!(names(&syms(src)), want, "{src}");
    }
}

#[test]
fn enum_forms() {
    let s = syms("enum class E { A, B, C }\nenum class F { X, Y; fun f() {} }\nenum class G { @Deprecated(\"x\") A { override fun g() = 1 }, B(), ; val v = 1 }\nenum class H { ; companion object }\nenum class I(val i: Int) { J(1), K(2),\n}\nenum class L { M\n    fun broken() {} }");
    assert_eq!(
        names(&s),
        [
            "E",
            "A",
            "B",
            "C",
            "F",
            "X",
            "Y",
            "f",
            "G",
            "A",
            "B",
            "v",
            "H",
            "Companion",
            "I",
            "i",
            "J",
            "K",
            "L",
            "M",
            "broken"
        ]
    );
    assert_eq!(find(&s, "J").3, "J(1)");
    let g = s
        .iter()
        .find(|x| x.0 == "A" && x.3.starts_with('@'))
        .unwrap();
    assert_eq!(g.3, "@Deprecated(\"x\") A { override fun g() = 1 }");
}

/// Whitespace inside backticks is not part of a name; regression for a
/// proptest failure (an NBSP inserted in the fixture's `` `area of all` ``).
#[test]
fn backticked_names_are_trimmed() {
    let s = syms("fun ` a`() {}\nfun `b `() {}\nfun `\u{a0}c\u{a0}`() {}\nval `\u{3000}d e\t` = 1\nfun ` `() {}");
    assert_eq!(names(&s), ["a", "b", "c", "d e", "` `"]);
    let mut src = SHAPES.to_string();
    let at = src.find("`area of all`").unwrap();
    src.insert(at + 1, '\u{a0}');
    let s = syms(&src);
    find(&s, "area of all");
    src.insert(at + "`\u{a0}area of all".len(), '\u{a0}');
    find(&syms(&src), "area of all");
}

/// A class or function header may continue on lines at its own column
/// (`constructor`, `:`, `where`, `>`): the body is still found. A
/// declaration without a body still ends at its line.
#[test]
fn header_continues_on_the_declaration_column() {
    for (src, want) in [
        ("class A\nconstructor(val x: Int) : B {\n    fun f() {}\n}", &["A", "x", "f"][..]),
        ("public actual class DefaultPool<T : Any>\nactual constructor(private val capacity: Int) : ObjectPool<T> {\n    fun g() {}\n}", &["DefaultPool", "capacity", "g"]),
        ("public value class R<out T>\n@PublishedApi internal constructor(val holder: Any?) {\n    val ok: Boolean get() = true\n}", &["R", "holder", "ok"]),
        ("class C<\n    T : Any,\n    >\nconstructor(val t: T) {\n    fun h() {}\n}", &["C", "t", "h"]),
        ("class C2<T : Any\n>(val t: T) {\n    fun h() {}\n}", &["C2", "t", "h"]),
        ("class D :\nBase(),\nIface {\n    fun i() {}\n}", &["D", "i"]),
        ("class E\n: Base() {\n    fun j() {}\n}", &["E", "j"]),
        ("class F<T>\nwhere T : Any {\n    fun k() {}\n}", &["F", "k"]),
    ] {
        let s = syms(src);
        assert_eq!(names(&s), want, "{src}");
        assert!(s[0].3.ends_with('}'), "{src}");
    }
    let s =
        syms("fun <T> f(t: T)\nwhere T : Any {\n    t\n}\nfun g(): Int\n-> Unit = {}\nval z = 1");
    assert_eq!(
        find(&s, "f").3,
        "fun <T> f(t: T)\nwhere T : Any {\n    t\n}"
    );
    // A line starting with `->` continues a function header.
    let s = syms("class A {\nfun f(): (Int)\n-> Int {\n    val local = 1\n}\n}");
    assert_eq!(names(&s), ["A", "f"]);
    assert_eq!(
        find(&s, "f").3,
        "fun f(): (Int)\n-> Int {\n    val local = 1\n}"
    );
    // Consecutive secondary constructors stay separate.
    let s = syms("class P(val a: Int) {\n    constructor() : this(0)\n    constructor(s: String) : this(s.length)\n}");
    assert_eq!(names(&s), ["P", "a", "P", "P"]);
    assert_eq!(s[2].3, "constructor() : this(0)");
    // Declarations without a body end at their line.
    let s = syms("interface I {\n    fun a()\n    fun b(): Int\n    val c: Int\n}\nabstract class E\nclass F\nexpect fun g()\nval z = 1");
    assert_eq!(names(&s), ["I", "a", "b", "c", "E", "F", "g", "z"]);
    assert_eq!(find(&s, "a").3, "fun a()");
    assert_eq!(find(&s, "F").3, "class F");
    // A script line after a class without a body is not its header.
    let s = syms("class G(val x: Int)\nprintln(G(1))\ntasks.register(\"x\") {\n    val inner = 1\n}\nval after = 2");
    assert_eq!(names(&s), ["G", "x", "after"]);
    assert_eq!(find(&s, "G").3, "class G(val x: Int)");
}

#[test]
fn package_forms() {
    let s = syms("package a.b.c\n\nimport x.y.*\n\nfun f() {}");
    assert_eq!(names(&s), ["a.b.c", "f"]);
    assert!(s[0].3.ends_with("fun f() {}"));
    // A stray `package` inside a class is not a package.
    assert_eq!(names(&syms("class A { package }")), ["A"]);
    assert_eq!(
        names(&syms("class A {\n    package x\n    fun f() {}\n}")),
        ["A", "f"]
    );
    assert_eq!(names(&syms("package\nfun f() {}")), ["f"]);
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "val a = \"open\nfun f() {}",
        "val a = \"\"\"open\nfun f() {}",
        "/* open /* nested */\nfun f() {}",
        "val a = \"${ open\nfun f() {}",
        "val c = 'ab'\nfun f() {}",
        "val c = '\nfun f() {}",
        "fun `open() {}",
        "val a = \"x\\\nfun f() {}",
    ] {
        assert!(errors(src), "{src}");
    }
    // Unbalanced brackets are not errors: the scanner resynchronizes.
    for (src, want) in [
        ("fun a() {\nfun b() {}", &["a"][..]),
        ("class A { fun f() { }\nval x = 1", &["A", "f", "x"]),
        ("}}\nfun a() {}\n)\nval b = 1", &["a", "b"]),
        ("fun a(\nval b = 1", &["a"]),
    ] {
        assert_eq!(names(&syms(src)), want, "{src}");
    }
    for src in ["", "\u{feff}", "// c", "/* c */", "'a'", "`a`"] {
        assert!(!errors(src), "{src}");
    }
}

/// Templates nested past the cap fail (and set `has_errors`); below it they
/// are one literal.
#[test]
fn template_depth_cap() {
    let nest = |n: usize| {
        format!(
            "val a = {}x{}\nfun f() {{}}",
            "\"${".repeat(n),
            "}\"".repeat(n)
        )
    };
    assert_eq!(names(&syms(&nest(lex::MAX_TEMPLATE_DEPTH))), ["a", "f"]);
    assert!(errors(&nest(lex::MAX_TEMPLATE_DEPTH + 1)));
    // Very deep nesting finishes on a small stack.
    let deep = nest(300_000);
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || KotlinExtractor.extract(&deep).has_errors)
        .unwrap();
    assert!(h.join().unwrap());
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}package p\r\n\r\nclass Ünï(val é: Int) {\r\n\u{a0}fun ä() = 1\u{3000}\r\n\u{a0}val b\u{2028}= 2\u{85}\r}\r\nfun 名前() {}\r\nval z = 1\r";
    let s = syms(src);
    assert_eq!(names(&s), ["p", "Ünï", "é", "ä", "b", "名前", "z"]);
    // Lines end at `\n` only, but a body's closing brace ends a function.
    assert_eq!(names(&syms("fun f() {}\rval z = 1\r")), ["f", "z"]);
    assert_eq!(names(&syms("val y = 1\rval z = 1\r")), ["y"]);
    assert_eq!(find(&s, "ä").3, "fun ä() = 1");
    for src in [
        "\u{feff}class A",
        "class\u{feff}A",
        "class A\u{feff}{}",
        "fun f() {}\r",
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
    let deep = format!("{}{}", "class A { ".repeat(300_000), "}".repeat(300_000));
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || KotlinExtractor.extract(&deep).symbols.len())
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
        KotlinExtractor.extract(&src);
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
        "'",
        "`",
        "$",
        "${",
        "\"${",
        "\"\"\"${",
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
        "class A(",
        "class A<",
        "class A {",
        "fun ",
        "fun f(",
        "fun <",
        "fun <T> A<",
        "val ",
        "val a.",
        "private ",
        "data ",
        "context(",
        "enum class E {",
        "A, ",
        "object ",
        "companion object ",
        "constructor(",
        "package a.",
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
    let members: String = (0..100_000)
        .map(|i| format!("    fun f{i}() = {i}\n"))
        .collect();
    let big_class = format!("class A {{\n{members}}}\n");
    let line = "class A(val a: Int) { fun f() = \"${a}\" } ".repeat(70_000);
    let nested_templates = format!(
        "val a = {}{}",
        "\"${ \"${".repeat(100_000),
        "}\" }\"".repeat(100_000)
    );
    let modifiers = format!("{}fun f() {{}}", "private ".repeat(200_000));
    let annotations = format!("{}fun f() {{}}", "@A ".repeat(200_000));
    let generics = format!(
        "fun {}T{}.f() {{}}",
        "<".repeat(200_000),
        ">".repeat(200_000)
    );
    for src in [
        big_class,
        line,
        nested_templates,
        modifiers,
        annotations,
        generics,
    ] {
        assert!(bounded(src) < std::time::Duration::from_secs(5));
    }
    let members: String = (0..100_000)
        .map(|i| format!("    fun f{i}() = {i}\n"))
        .collect();
    let s = KotlinExtractor
        .extract(&format!("class A {{\n{members}}}\n"))
        .symbols;
    assert_eq!(s.len(), 100_001);
}

#[test]
fn metadata() {
    assert_eq!(KotlinExtractor.language(), "kotlin");
    assert_eq!(KotlinExtractor.extensions(), ["kt", "kts"]);
    assert!(KotlinExtractor.version().starts_with("kotlin-scan-1+tok"));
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
        check(&src, &KotlinExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(class A \\{|data class B\\(val b: Int\\) \\{|\\}|fun f\\(\\) \\{|fun A\\.g\\(\\) = 1|fun <T> List<T>\\.h\\(\\)|val x = 1|var y: Int|const val Z = 1|object O \\{|companion object \\{|interface I \\{|fun interface J \\{|enum class E \\{|A, B;|A\\(1\\) \\{|constructor\\(\\)|init \\{|typealias T = U|package a\\.b|@Ann|@file:J\\(\"x\"\\)|context\\(C\\)|private|\"\\$\\{|\"\\$\\{ \"\\} \"|\\}\"|\"\"\"|'\\{'|'\"'|`a b`|/\\* /\\*|\\*/|//c|\\{|\\(|\\)|<|>|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &KotlinExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..2500, noise in "[{}()\\[\\]<>;=\"'`$#/*@!|&.\t\n\r\u{feff}\u{a0}é]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &KotlinExtractor.extract(&src));
    }
}
