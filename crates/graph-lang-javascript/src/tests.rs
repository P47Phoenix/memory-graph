use super::*;
use proptest::prelude::*;

type Sym = (String, SymbolKind, String, String);

fn syms(src: &str) -> Vec<Sym> {
    let ex = JavaScriptExtractor.extract(src);
    assert!(!ex.has_errors);
    assert_nested(&ex);
    ex.symbols
        .into_iter()
        .map(|s| {
            let text = src[s.span.start as usize..s.span.end as usize].to_string();
            (s.name, s.kind, s.lang_kind.unwrap(), text)
        })
        .collect()
}

fn find<'a>(s: &'a [Sym], name: &str) -> &'a Sym {
    s.iter()
        .find(|x| x.0 == name)
        .unwrap_or_else(|| panic!("{name} not found in {s:#?}"))
}

fn assert_nested(ex: &Extraction) {
    for a in &ex.symbols {
        for b in &ex.symbols {
            let (a, b) = (&a.span, &b.span);
            let disjoint = a.end <= b.start || b.end <= a.start;
            let nested =
                (a.start <= b.start && b.end <= a.end) || (b.start <= a.start && a.end <= b.end);
            assert!(disjoint || nested, "partial overlap {a:?} {b:?}");
        }
    }
}

const SRC: &str = r#"// util
export async function load(url) {
  function inner() { return '}'; }
  return fetch(url);
}
export default class Cart extends Base {
  #items = [];
  constructor(a) { super(a); }
  static create() { return new Cart(); }
  get size() { return this.#items.length; }
  set size(v) {}
  async *walk() { yield 1; }
}
const add = (a, b) => a + b;
let sq = x => x * x
var h = function named() { return "{"; };
const k = async () => {
  const deep = () => 1;
};
const notFn = 5;
"#;

#[test]
fn declarations() {
    let s = syms(SRC);
    let k = |n: &str| {
        let x = find(&s, n);
        (x.1, x.2.as_str())
    };
    assert_eq!(k("load"), (SymbolKind::Function, "function"));
    assert_eq!(k("inner"), (SymbolKind::Function, "function"));
    assert_eq!(k("Cart"), (SymbolKind::Type, "class"));
    assert_eq!(k("constructor"), (SymbolKind::Method, "constructor"));
    assert_eq!(k("create"), (SymbolKind::Method, "method"));
    assert_eq!(k("walk"), (SymbolKind::Method, "method"));
    assert_eq!(k("add"), (SymbolKind::Function, "arrow_fn"));
    assert_eq!(k("sq"), (SymbolKind::Function, "arrow_fn"));
    assert_eq!(k("h"), (SymbolKind::Function, "fn_expr"));
    assert_eq!(k("named"), (SymbolKind::Function, "function"));
    assert_eq!(k("k"), (SymbolKind::Function, "arrow_fn"));
    assert_eq!(k("deep"), (SymbolKind::Function, "arrow_fn"));
    let sizes: Vec<_> = s
        .iter()
        .filter(|x| x.0 == "size")
        .map(|x| x.2.as_str())
        .collect();
    assert_eq!(sizes, ["get", "set"]);
    assert!(s.iter().all(|x| x.0 != "notFn"));
    assert!(find(&s, "load").3.starts_with("export async function load"));
    assert!(find(&s, "Cart").3.starts_with("export default class Cart"));
    assert_eq!(find(&s, "add").3, "const add = (a, b) => a + b;");
    assert_eq!(find(&s, "sq").3, "let sq = x => x * x");
    assert_eq!(
        find(&s, "h").3,
        "var h = function named() { return \"{\"; };"
    );
    assert_eq!(find(&s, "walk").3, "async *walk() { yield 1; }");
}

#[test]
fn arrow_in_call_arguments() {
    let s = syms("app.get('/', (req, res) => res.send('x'));\nconst f = y => g(y), z = 1;\n");
    assert_eq!(find(&s, "f").3, "const f = y => g(y)");
}

#[test]
fn review_regressions() {
    // Declarations in an arrow body stay inside the arrow (was a partial overlap).
    let s = syms("const f = () => function\n g(){ }\n");
    assert_eq!(find(&s, "f").3, "const f = () => function");
    assert!(s.iter().all(|x| x.0 != "g"));
    // Empty arrow bodies are not symbols (was a partial overlap).
    syms("const g = (x) =>const g = (x) =>,");
    syms("f(a => , b => ; c => ) d => ]");
    // A quote inside a regex does not hide later symbols.
    let s = syms("const s = x => x.replace(/'/g, ''); function c(){}\nconst q = s.split(/\"/); function after2(){}");
    find(&s, "c");
    find(&s, "after2");
    // Heritage clauses are not the class body.
    let s = syms("class A extends mix({a(){}}) { m(){} }");
    assert_eq!(find(&s, "A").3, "class A extends mix({a(){}}) { m(){} }");
    find(&s, "m");
    assert!(s.iter().all(|x| x.0 != "a"));
    // Chained / continued expression bodies span lines.
    let s = syms("const f = async () =>\n  fetch(u)\n  .then(r => r.json())\n  .catch(e => e);\nconst n = x =>\n  x ? 1\n  : 2;\n");
    assert!(find(&s, "f").3.ends_with(".catch(e => e);"));
    assert!(find(&s, "n").3.ends_with(": 2;"));
    // JSX closing tags are not regex literals.
    let s = syms("const App = () => (\n  <div onClick={() => { go() }}>{items.map(i => <li>{i}</li>)}</div>\n);\nfunction z(){}");
    assert!(find(&s, "App").3.ends_with(");"));
    find(&s, "z");
    // Private members keep `#`.
    let s = syms("class P { #p() {} p() {} }");
    find(&s, "#p");
    find(&s, "p");
}

#[test]
fn bom_and_non_ascii_positions() {
    let src = "\u{feff}const é = () => 1;\nfunction ü() {}";
    let ex = JavaScriptExtractor.extract(src);
    let u = ex.symbols.iter().find(|s| s.name == "ü").unwrap();
    assert_eq!((u.span.start_line, u.span.start_col), (2, 1));
    assert_eq!(ex.symbols[0].span.start_col, 1);
}

#[test]
fn malformed_input_degrades() {
    for src in [
        "function f( {",
        "class { }",
        "class A {",
        "const x = (",
        "const f = () =>",
        "var r = /[}]/; function g() {}",
        "}}}{{{",
        "",
    ] {
        let ex = JavaScriptExtractor.extract(src);
        assert!(!ex.has_errors, "{src}");
        assert_nested(&ex);
    }
}

proptest! {
    #[test]
    fn token_soup_keeps_spans_valid(
        parts in proptest::collection::vec(
            prop_oneof![
                Just("function"), Just("class"), Just("const"), Just("let"), Just("a"),
                Just("b"), Just("{"), Just("}"), Just("("), Just(")"), Just("["), Just("]"),
                Just(";"), Just("="), Just("=>"), Just(","), Just("async"), Just("export"),
                Just("get"), Just("static"), Just("*"), Just("\n"), Just("'s'"), Just("//c\n"),
                Just("/"), Just("=> ,"), Just("=> )"), Just("=> ;"), Just("function\n"), Just("#"), Just("extends"), Just(".then"), Just("/x/"),
            ],
            0..40,
        )
    ) {
        let src = parts.join(" ");
        let ex = JavaScriptExtractor.extract(&src);
        prop_assert!(!ex.has_errors);
        for s in &ex.symbols {
            prop_assert!(s.span.start < s.span.end && s.span.end as usize <= src.len());
            prop_assert!(ex.tokens.iter().any(|t| t.span.start == s.span.start));
            prop_assert!(ex.tokens.iter().any(|t| t.span.end == s.span.end));
            prop_assert!(!s.name.is_empty());
        }
        assert_nested(&ex);
    }
}

/// Runs `f` on a thread with the indexer's 2 MB stack, so a recursion that
/// grows with nesting depth overflows here as it would in production.
fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn deep_nesting_is_capped_not_a_stack_overflow() {
    let n = 20_000;
    for (open, close) in [("class A { m() {", "} }"), ("const f = () => {", "};")] {
        for balanced in [true, false] {
            let mut src = open.repeat(n);
            if balanced {
                src.push_str(&close.repeat(n));
            }
            let ex = on_small_stack(move || JavaScriptExtractor.extract(&src));
            if balanced {
                // Outer declarations are kept, at most MAX_DEPTH levels deep.
                assert!(!ex.symbols.is_empty(), "{open}");
                assert!(ex.symbols.len() <= 2 * MAX_DEPTH + 2, "{open}");
                assert_eq!(ex.symbols[0].span.start, 0);
            }
        }
    }
}

thread_local! {
    /// See `memo_on`.
    pub(crate) static MEMO: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Symbols of `src` from `ex` with the scan memos off.
fn without_memo(ex: &dyn Extractor, src: &str) -> Vec<SymbolDecl> {
    MEMO.with(|m| m.set(false));
    let out = ex.extract(src).symbols;
    MEMO.with(|m| m.set(true));
    out
}

proptest! {
    /// The memos never change what is found: a random prefix (which fills
    /// them with failed and successful scans, often unterminated) followed
    /// by real code gives the same symbols with the memos on and off.
    #[test]
    fn memos_do_not_change_symbols(
        parts in proptest::collection::vec(prop_oneof![Just("class"), Just("extends"), Just("A"), Just("{"), Just("}"), Just("("), Just(")"), Just("["), Just("]"), Just(";"), Just("="), Just("=>"), Just("<"), Just(">"), Just(","), Just("\"s"), Just("`"), Just("function")], 0..60),
        code_first in any::<bool>(),
    ) {
        let soup = parts.join(" ");
        let code = "class A extends B { m() {} }\nclass C extends mix({ a() {} }) { n() {} }\nfunction f() { class D { } }\n";
        let src = if code_first { format!("{code}{soup}") } else { format!("{soup}\n{code}") };
        let ex: &dyn Extractor = &JavaScriptExtractor;
            prop_assert_eq!(ex.extract(&src).symbols, without_memo(ex, &src), "{}", src);
    }
}

/// #143: reserved words are classed `keyword`; a contextual word (`let`) and
/// reserved words used as property names (`a.new`, `a?.delete`, `#if`,
/// `{ default: 1 }`) stay identifiers.
#[test]
fn keywords_are_classed_keyword() {
    use graph_core::TokenClass;
    let src = "function f() { let o = { default: 1, class: 2 }; return a.new + a?.delete; }\nclass A { #if = 1 }";
    let toks = JavaScriptExtractor.extract(src).tokens;
    let class = |text: &str| {
        toks.iter()
            .filter(|t| t.text == text)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    assert_eq!(class("function"), [TokenClass::Keyword]);
    assert_eq!(class("return"), [TokenClass::Keyword]);
    assert_eq!(class("let"), [TokenClass::Identifier]);
    for w in ["default", "new", "delete", "if"] {
        assert_eq!(class(w), [TokenClass::Identifier], "{w}");
    }
    assert_eq!(
        class("class"),
        [TokenClass::Identifier, TokenClass::Keyword]
    );
    assert!(JavaScriptExtractor
        .version()
        .starts_with("javascript-scan-2+kw1+deep1+tok"));
}

/// Review of #164: `default:` in a switch body is the keyword; reserved
/// method names in classes and object literals are names, statements stay
/// keywords; JSX attributes `class=` / `for=` are names; `o?.class` too.
#[test]
fn keyword_classing_edge_cases() {
    use graph_core::TokenClass::{Identifier as I, Keyword as K};
    let classes = |src: &str, word: &str| {
        JavaScriptExtractor
            .extract(src)
            .tokens
            .iter()
            .filter(|t| t.text == word)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    assert_eq!(classes("switch (x) { default: f(); }", "default"), [K]);
    assert_eq!(
        classes("switch (x) { case 1: g(); default: f(); }", "default"),
        [K]
    );
    assert_eq!(
        classes("switch (x) { case 1: { if (a) { b(); } } }", "if"),
        [K]
    );
    assert_eq!(
        classes("class A { delete() { if (x) { y(); } } }", "delete"),
        [I]
    );
    assert_eq!(
        classes("class A { delete() { if (x) { y(); } } }", "if"),
        [K]
    );
    assert_eq!(
        classes("class A { static get default() { return 1; } }", "default"),
        [I]
    );
    assert_eq!(
        classes("const o = { new() { return 1; }, x: 2 };", "new"),
        [I]
    );
    assert_eq!(
        classes(
            "function f() { if (a) { b(); } ; while (c) { d(); } }",
            "if"
        ),
        [K]
    );
    assert_eq!(
        classes(
            "function f() { if (a) { b(); } ; while (c) { d(); } }",
            "while"
        ),
        [K]
    );
    assert_eq!(classes("const o = { default: 1 };", "default"), [I]);
    assert_eq!(classes("x = o?.class;", "class"), [I]);
    assert_eq!(
        classes("const e = <label for=\"n\" class={c}>x</label>;", "for"),
        [I]
    );
    assert_eq!(
        classes("const e = <label for=\"n\" class={c}>x</label>;", "class"),
        [I]
    );
    assert_eq!(classes("for (const k in o) {}", "for"), [K]);
    assert_eq!(classes("export default f;", "default"), [K]);
}

/// At most `MAX_SYMBOL_DEPTH` symbols nest, and what follows a deeper nest is found, in
/// the right declaration (#463).
#[test]
fn symbols_nest_to_a_limit() {
    for (open, close) in [
        ("function a() { ", "} "),
        ("const a = function () { ", "}; "),
        ("const a = () => { ", "}; "),
    ] {
        for n in [
            MAX_SYMBOL_DEPTH - 2,
            MAX_SYMBOL_DEPTH - 1,
            MAX_SYMBOL_DEPTH,
            3 * MAX_SYMBOL_DEPTH,
        ] {
            let src = format!(
                "function outer() {{ {}{}function w() {{}} }} function z() {{}}",
                open.repeat(n),
                close.repeat(n)
            );
            let s = syms(&src);
            let count = |name: &str| s.iter().filter(|x| x.0 == name).count();
            assert_eq!(count("a"), n.min(MAX_SYMBOL_DEPTH - 1), "{open:?} {n}");
            let text = |name: &str| &s.iter().find(|x| x.0 == name).expect(name).3;
            assert!(text("outer").contains(text("w").as_str()), "{open:?} {n}");
            assert!(!text("outer").contains(text("z").as_str()), "{open:?} {n}");
        }
    }
}

/// The symbols of `src` in a file marked as Flow.
fn flow_syms(src: &str) -> Vec<Sym> {
    syms(&format!("// @flow\n{src}"))
}

/// `(name, lang_kind)` of every symbol.
fn kinds(src: &str) -> Vec<(String, String)> {
    flow_syms(src).into_iter().map(|s| (s.0, s.2)).collect()
}

/// The names of `syms`.
fn kinds_of(syms: &[Sym]) -> Vec<String> {
    syms.iter().map(|s| s.0.clone()).collect()
}

/// Asserts that `decl` is one symbol `name` of `lang_kind` spanning all of
/// it, and that the code around it is still found.
fn assert_flow(decl: &str, name: &str, lang_kind: &str) {
    let src = format!("function before() {{}}\n{decl}\nfunction after() {{}}\n");
    let s = flow_syms(&src);
    assert_eq!(s.first().map(|x| x.0.as_str()), Some("before"), "{src}");
    assert_eq!(s.last().map(|x| x.0.as_str()), Some("after"), "{src}");
    assert!(s.iter().any(|x| x.0 == name), "{src}");
    let x = find(&s, name);
    assert_eq!((x.2.as_str(), x.3.as_str()), (lang_kind, decl), "{src}");
}

/// #470: function headers with Flow annotations.
#[test]
fn flow_function_headers() {
    for ty in [
        "number",
        "?T",
        "?Array<?T>",
        "{a: number, b?: string}",
        "{| +a: number, -b: T |}",
        "{[key: string]: T, ...}",
        "Array<{a: () => void}>",
        "Map<string, Array<T>>",
        "() => void",
        "(x: T, ...rest: Array<U>) => {a: T}",
        "T => void",
        "<T>(x: T) => T",
        "A | B | 'c' | 1 | -1 | null",
        "\n  | A\n  | B",
        "A & {b: C}",
        "[A, B]",
        "T[]",
        "T['a'][]",
        "T?.['a']",
        "*",
        "typeof x",
        "typeof a.b",
        "React$Node",
        "$ReadOnly<{a: T}>",
        "React.Element<typeof Foo>",
        "Promise<void>",
        "boolean %checks",
        "%checks",
        "x is T",
        "implies x is T",
        "keyof T",
        "T extends U ? V : W",
        "interface {a: T}",
        "component(ref: T) renders U",
        "component<T>(ref: T)",
        "component<T>(ref: T) renders U",
        "hook <T>(x: T) => void",
        "keyof {a: 1}",
        "renders {a: 1}",
        "hook (x: T) => U",
        "renders? T",
        "(A | B)",
        "readonly",
        "type",
    ] {
        assert_flow(
            &format!("function f(a: T, b?: U = 1): {ty} {{ return 1; }}"),
            "f",
            "function",
        );
        assert_flow(
            &format!("const f = function (a: T): {ty} {{}};"),
            "f",
            "fn_expr",
        );
        let class = format!(
            "class C {{ a() {{}}\n static async m(a: T): {ty} {{ if (x) {{}} }}\n z() {{}} }}"
        );
        assert_flow(&class, "C", "class");
        assert_eq!(kinds(&class).len(), 4, "{class}");
        // An arrow's return type takes no function type without parentheses.
        if !ty.contains("=>") || ty.starts_with(['{', 'A']) {
            assert_flow(
                &format!("const f = async (a: T): {ty} => {{ g(); }};"),
                "f",
                "arrow_fn",
            );
            assert_flow(
                &format!("const f = (a: T): {ty} => (a: any);"),
                "f",
                "arrow_fn",
            );
        }
        if ty.contains("%checks") {
            continue; // A predicate, not a type.
        }
        assert_flow(&format!("const f: {ty} = (a) => a;"), "f", "arrow_fn");
        assert_flow(&format!("export type A = {ty};"), "A", "type");
        assert_flow(&format!("opaque type A: {ty} = {ty};"), "A", "opaque_type");
    }
    for decl in [
        "function f<T>(a: T) {}",
        "function f<+T: {a: () => void} = {}, -U>(a: T): U {}",
        "export default async function f(a: T): Promise<void> {}",
        "async function* f(a): AsyncGenerator<T> {}",
    ] {
        assert_flow(decl, "f", "function");
    }
    assert_flow("const f = <T>(a: T): T => a;", "f", "arrow_fn");
    assert_flow("const f = async <T>(a: T) => a;", "f", "arrow_fn");
    assert_flow("const f = function g<T>(a: T) {};", "f", "fn_expr");
    assert_flow("const f = (a: T): (U) => a;", "f", "arrow_fn");
    assert_flow("const f = (a): ((x: T) => U) => { g(); };", "f", "arrow_fn");
}

#[test]
fn flow_classes() {
    let src = "export default class A<+T: {a: B} = {}, U> extends C<{| a: T |}, {b: U}> implements I<{c: T}> {
  props: {a(): void, b: T};
  +x: T;
  static -y: (a: T) => void = (a) => {};
  #z: Array<T> = [];
  onClick: (e: Event) => void
  state: State = { a: f(1) };
  g = function (a: T): U {};
  h = async (a: T): U => { k(); };
  t = a ? f(b) : c
  constructor(a: T) { super(a); }
  get p(): T { return 1; }
  set p(v: T): void {}
  static async m<V>(a: V): Promise<V> { return a; }
  #q(a: T): %checks { function inner(a): T {} }
  r = a ? f(b) : (c) => {}
  last(): {a: T} | null {}
}
class B {}";
    let s = kinds(src);
    let s: Vec<_> = s.iter().map(|(n, k)| (n.as_str(), k.as_str())).collect();
    assert_eq!(
        s,
        [
            ("A", "class"),
            ("constructor", "constructor"),
            ("p", "get"),
            ("p", "set"),
            ("m", "method"),
            ("#q", "method"),
            ("inner", "function"),
            ("last", "method"),
            ("B", "class"),
        ]
    );
    let m = flow_syms(src);
    assert!(find(&m, "A").3.ends_with("| null {}\n}"));
    assert_eq!(find(&m, "last").3, "last(): {a: T} | null {}");
}

/// Declarations only Flow has.
#[test]
fn flow_declarations() {
    for (decl, name, kind) in [
        ("type A = B;", "A", "type"),
        (
            "export type A<T, +U: V = W> = {a: T, type: U, class: V};",
            "A",
            "type",
        ),
        ("type React$Node = A;", "React$Node", "type"),
        ("type $A = B;", "$A", "type"),
        ("type A = {\n  a: T,\n}", "A", "type"),
        ("type type = type;", "type", "type"),
        (
            "type A = interface extends B<{a: T}> { c: T };",
            "A",
            "type",
        ),
        ("type A = typeof type;", "A", "type"),
        ("opaque type A = B;", "A", "opaque_type"),
        ("export opaque type A<T>: B<T> = C;", "A", "opaque_type"),
        ("declare opaque type A;", "A", "opaque_type"),
        ("opaque type A super B = C;", "A", "opaque_type"),
        ("opaque type A super B extends C = D;", "A", "opaque_type"),
        (
            "export opaque type A<T>\n  super B<T>\n  extends C\n  = D;",
            "A",
            "opaque_type",
        ),
        (
            "declare export opaque type A extends C;",
            "A",
            "opaque_type",
        ),
        ("declare class $A {}", "$A", "class"),
        (
            "declare export class $A$B<T> extends $C { a: T }",
            "$A$B",
            "class",
        ),
        ("declare namespace A {}", "A", "namespace"),
        ("declare export opaque type A: B;", "A", "opaque_type"),
        ("interface A { m(): void; +a: T }", "A", "interface"),
        (
            "export interface A<T> extends B<{a: T}>, C { a: T }",
            "A",
            "interface",
        ),
        ("declare type A = B;", "A", "type"),
        ("declare interface A {}", "A", "interface"),
        (
            "component A(a: T, 'b-c' as d: U, ...rest: V) renders? B { return <C />; }",
            "A",
            "component",
        ),
        ("component A() renders* B {}", "A", "component"),
        ("export default component A<T>(ref: T) {}", "A", "component"),
        ("hook useA<T>(a: T): U { return a; }", "useA", "hook"),
        ("export hook useA(a) {}", "useA", "hook"),
        ("declare component A(a: T) renders B;", "A", "component"),
        ("declare component A(a: T);", "A", "component"),
        ("declare export hook useA(a: T): U;", "useA", "hook"),
        ("declare function f(a: T): U;", "f", "function"),
        (
            "declare export default function f<T>(a: T): U;",
            "f",
            "function",
        ),
        ("declare function f(a: T): U", "f", "function"),
        (
            "declare function f(a: T): boolean %checks(typeof a === 'string');",
            "f",
            "function",
        ),
        (
            "declare class A$B<T> extends C<T> mixins D { a: T }",
            "A$B",
            "class",
        ),
    ] {
        assert_flow(decl, name, kind);
        assert_eq!(kinds(decl).len(), 1, "{decl}");
    }
    let src = "declare export class A extends B<{a: T}> {
  static m<T>(a: T): U;
  +p: () => void;
  constructor(a: T): void,
  get g(): T
  n(): {a: T}
}
declare module 'm' {
  declare type T = U;
  declare function f(): T;
  declare module.exports: { f: T };
}
declare module N { declare var x: T; declare class C {} }
declare var y: (a: T) => U;
declare export var z: T;
declare export default T;
declare export * from 'm';
declare module.exports: T;";
    let s = kinds(src);
    let s: Vec<_> = s.iter().map(|(n, k)| (n.as_str(), k.as_str())).collect();
    assert_eq!(
        s,
        [
            ("A", "class"),
            ("m", "method"),
            ("constructor", "constructor"),
            ("g", "get"),
            ("n", "method"),
            ("m", "module"),
            ("T", "type"),
            ("f", "function"),
            ("N", "module"),
            ("C", "class"),
        ]
    );
    let m = flow_syms(src);
    assert_eq!(m[1].3, "static m<T>(a: T): U;");
    assert_eq!(m[2].3, "constructor(a: T): void");
    assert_eq!(m[3].3, "get g(): T");
    assert_eq!(m[5].1, SymbolKind::Module);
    assert!(m[5].3.starts_with("declare module 'm' {") && m[5].3.ends_with("};\n}"));
    // A function type ends where the next statement starts.
    let s = flow_syms("type A = B\ntype C = | D\nopaque type E: F\nfunction f(): A\n{}\n");
    let text: Vec<_> = s.iter().map(|x| x.3.as_str()).collect();
    assert_eq!(
        text,
        [
            "type A = B",
            "type C = | D",
            "opaque type E: F",
            "function f(): A\n{}"
        ]
    );
    // Imports, exports and casts declare nothing.
    assert!(flow_syms(
        "import type A from 'a';\nimport type { B, C as D } from 'b';\nimport typeof E from 'e';\n\
         import {type F, typeof G} from 'f';\nexport type { H } from 'h';\nexport type * from 'i';\n\
         const x = (y: any);\nconst z = ((y: any): T);\nconst w: { type: A, m(): B } = v;\nlet u: A;\n"
    )
    .is_empty());
}

/// Flow's words are names in plain JavaScript, and its `:` has other uses.
#[test]
fn plain_javascript_is_not_flow() {
    for src in [
        "type = 5;",
        "type\nfoo = 3;",
        "declare\nfoo();",
        "a.type; a.declare; a.interface = {};",
        "var type, opaque, component = 1, hook, interface_;",
        "hook(a); component(b); { type: x }",
        "hook\nuseA(a)\n{ b }",
        "component\nA(a)\n{ b }",
        "opaque\ntype\nA = 1",
        "interface\nA\n{ }",
        "type(a) ? b : c;",
        "x = a ? (b) : c => d;",
        "x = a ? (b) : (c) => { d };",
        "const x = a ? (b) : c => d;",
        "const x = (a) ? (b) : c => d;",
        "const x = a ? f(b) : { c };",
        "switch (type) { case x: (a); case (b): { } default: hook(c); }",
        "label: for (;;) { continue label; }",
        "x = { type: a, declare: b, hook: c, f: (a), g: function () {} };",
        "x = /type A = b;/; y = a / type / b;",
        "x = a < b > (c);",
        "f(type, declare, opaque);",
        "declare module.exports = 1;",
        "module 'm' { }",
        "a = module\n'm'\n{ }",
        "declare module '' { }",
        "declare namespace 'm' { }",
        "namespace N { }",
        "f(a) type B = 1;",
        "function f(a) : ",
        "function f(a);",
        "function f<T(a) {}",
        "declare function;",
        "type A",
        "type A;",
        "type A =",
        "type A = ;",
        "type A < B",
        "interface A;",
        "interface A",
        "component A",
        "component A(b);",
        "hook A(b): T;",
        "opaque type",
        "opaque a b;",
        "opaque type\nA = 1",
        "declare class",
        "hook 'a'(b) { }",
        "component 'A'(b) { }",
        "component A { b }",
        "component A(b): T { }",
        "hook a(b) renders T { }",
        "type A => b;",
        "type 'A' = B;",
        "interface 'A' { }",
        "interface in foo\n{ }",
        "interface in { }",
        "interface instanceof { }",
        "interface instanceof foo\n{ }",
        "a$interface A { }",
        "interface to the { name }",
        "interface A\n<B> { }",
        "component A\n<B>(c) { }",
        "hook in (a) { b }",
        "component instanceof (a) { b }",
        "hook the (a) { b }",
        "component of (a) { b }",
        "type$A = B;",
        "$type A = B;",
        "interface$A$ { }",
    ] {
        for syms in [syms, flow_syms] {
            assert!(syms(src).is_empty(), "{src}: {:?}", syms(src));
            // What follows is found (an open bracket or type may take it).
            let more = format!("{src};\nfunction after() {{}}\n");
            assert!(syms(&more).iter().any(|s| s.0 == "after"), "{more}");
        }
    }
    // The line before keeps its extent, and `declare` alone is no prefix.
    let s = flow_syms("declare\nfunction f() {}\nconst g = a => b\ntype\nh = 1\n");
    assert_eq!(s[0].3, "function f() {}");
    assert_eq!(s[1].3, "const g = a => b");
    // Class fields: a ternary is no return type.
    let s = kinds(
        "class A {\n  a = b ? c(d) : { e }\n  f() {}\n  g = b ? c(d) : h\n  i() {}\n  static static static\n  get j() {}\n  type = 1; k() {}\n  declare() {}\n}",
    );
    let names: Vec<_> = s.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(names, ["A", "f", "i", "j", "k", "declare"]);
}

/// Flow is read only where the file shows it (#470): everything else is
/// plain JavaScript, with its JSX text.
#[test]
fn flow_needs_a_sign_of_it() {
    let decl = "function f(a: T): U {}\ntype A = B;\n";
    let signs = [
        "// @flow\n",
        "/**\n * Copyright\n *\n * @flow strict-local\n */\n'use strict';\n",
        "/* @noflow */",
        "#!/usr/bin/env node\n// c\n/* @flow */\n",
        "\u{feff}// @flow\n",
        "a();\nimport type B from 'b';\n",
        "import type {B} from 'b';\n",
        "import type * as B from 'b';\n",
        "import type from from 'b';\n",
        "import type B, {C as D, $E} from 'b';\n",
        "import typeof B from 'b';\n",
        "export type C = D;\n",
        "export type {C} from 'd';\n",
        "export type * from 'd';\n",
        "export opaque type C = D;\n",
        "export interface C {}\n",
        "function g() {}\ndeclare class C {}\n",
        "a(); declare var b: C;\n",
        "a < b; c() < d; e[0] < f;\ndeclare var b: C;\n",
        "declare export default T;\n",
        "export declare class C {}\n",
        "declare module 'm' {}\n",
        "declare namespace N {}\n",
        "declare class $N {}\n",
        "export opaque type C super D = E;\n",
        "declare module.exports: T;\n",
        "export component C() {}\n",
        "declare function g(a: T): U;\n",
        "declare const b: C;\n",
        "declare let b: C;\n",
        "declare enum C {}\n",
        "declare type C = D;\n",
        "declare opaque type C;\n",
        "declare interface C {}\n",
        "declare hook useC(): D;\n",
        "declare export var b: C;\n",
        "export component C<T>() {}\n",
        "export hook useC() {}\n",
        "declare component C();\n",
        "export interface C extends D {}\n",
        "a<b;c()<d;e[0]<f;\ndeclare var b: C;\n",
    ];
    for sign in signs {
        // Cut short anywhere, it is read without a fault.
        for (i, _) in sign.char_indices() {
            syms(&sign[..i]);
        }
        let names: Vec<_> = kinds_of(&syms(&format!("{sign}{decl}")));
        assert!(
            names.contains(&"f".into()) && names.contains(&"A".into()),
            "{sign}"
        );
    }
    for no_sign in [
        "",
        "// a@flowers.example @flow_x @flows\n",
        "'use strict'; // @flow\n",
        "const a = '@flow';\n",
        "import type from 'b';\n",
        "import type, {b} from 'b';\n",
        "import {type} from 'b';\n",
        "import types from 'b';\n",
        "import a from 'b';\n",
        "import * as a from 'b';\n",
        "import a, {b} from 'b';\n",
        "declare class {}\n",
        "declare module a b\n",
        "export type\n",
        "export hook\n(a);\n",
        "export {type};\n",
        "export const type = 1;\n",
        "declare\nclass C {}\n",
        "declare = b;\n",
        "declare.class.b;\n",
        "a.declare; f(declare, module);\n",
        "a(() => {\n  declare class C {}\n});\n",
        "function g() {\n  import type B from 'b';\n}\n",
        "[\nexport type C = D\n];\n",
        "var declare, module = 1;\n",
        "const a = <p>\n  export type T of\n  import type {b} from\n  declare class C\n</p>;\n",
        "const a = <p>\n  declare class C {b}\n  type A = b\n</p>;\n",
        "a ? <>\n  export type C = {b}\n</> : b;\n",
        "export default <p>\n  declare class C {b}\n</p>;\n",
        "import type B of 'b';\n",
        "import type * 1 from 'b';\n",
        "export type\nB = 1;\n",
        "g(<p>\n  export type T of\n  declare class of\n</p>);\n",
        "function g() { return <p>\n  declare function of\n  import type {b}\n</p>; }\n",
    ] {
        let s = syms(&format!("{no_sign}\n{decl}"));
        assert!(!s.iter().any(|s| s.0 == "A" || s.0 == "f"), "{no_sign}");
    }
}

/// The review's cases: JSX text and class fields read as before Flow.
#[test]
fn plain_classes_and_jsx_text_read_as_before() {
    let jsx = [
        "<p>\n  interface to the {name} server\n</p>",
        "<p>\n  type a = b\n</p>",
        "<p>\n  hook useX (a) {b}\n</p>",
        "<p>\n  the component Of (a) {b}\n</p>",
        "<p>function f (a): {b} {c}</p>",
        "<p>we declare class A {b}</p>",
    ];
    let found: Vec<Vec<String>> = jsx
        .iter()
        .map(|j| kinds_of(&syms(&format!("const x = {j};\n"))))
        .collect();
    let none = Vec::<String>::new();
    assert_eq!(found[..5], vec![none; 5][..]);
    assert_eq!(
        syms("const x = <p>we declare class A {b}</p>;")[0].3,
        "class A {b}"
    );
    // The same in a Flow file.
    for (src, want) in [
        (
            "class A { x = i < n\n foo() {}\n y = c ? j > (k) : z\n bar() {} }",
            &["A", "foo", "bar"][..],
        ),
        (
            "class A { x = a ? f(b) : typeof as\n static { g() } }",
            &["A"],
        ),
        (
            "class A { x = a ? f(b) : typeof is\n static { g() } }",
            &["A"],
        ),
        (
            "class A { x = a ? f(b) : typeof renders\n static { g() } }",
            &["A"],
        ),
        (
            "class A { x = a ? b\n : f(b) : { c }\n g() {} }",
            &["A", "g"],
        ),
        ("class A { x = a ?\n f(b) : c\n g() {} }", &["A", "g"]),
        ("class A { x = a +\n f(b) \n g() {} }", &["A", "g"]),
        (
            "class Pager { first = this.wrap ? next(0) : this.index < this.total\n render() { return 1 }\n reset() { return 2 }\n last = this.index > 0\n close() {} }",
            &["Pager", "render", "reset", "close"],
        ),
        ("class Q3 { x = a ? f(b) : typeof {}\n y() {} }", &["Q3", "y"]),
        ("class A { x = a < b\n g() {}\n y = c > (d) }", &["A", "g"]),
    ] {
        assert_eq!(kinds_of(&syms(src)), want, "{src}");
        assert_eq!(kinds_of(&flow_syms(src)), want, "{src}");
    }
    // Members with types, whatever the field before them ends in.
    for field in [
        "x: T", "x: T<U>", "x = 1", "x = f()", "x = []", "x: *", "x;", "m() {}", "x: T,",
        "@@i(): T",
    ] {
        let src = format!("declare class A {{ {field}\n g(a: T): U\n static h<T>(): U }}");
        let names = kinds_of(&flow_syms(&src));
        assert!(
            names.ends_with(&["g".into(), "h".into()]),
            "{src}: {names:?}"
        );
    }
}

/// Declarations inside a component's or hook's body, and none of a type in a
/// file without a sign of Flow.
#[test]
fn bodies_of_components_and_hooks_are_read() {
    let body =
        "{\n  function g(a: T): U {}\n  const h = (a: T): U => a;\n  class D { m(): T {} }\n}";
    for head in [
        "component A(a: T) renders B ",
        "component A() ",
        "hook useA(a: T): U ",
        "export default hook useA<T>() ",
    ] {
        let s = flow_syms(&format!("{head}{body}\nfunction after() {{}}\n"));
        assert_eq!(kinds_of(&s)[1..], ["g", "h", "D", "m", "after"], "{head}");
        assert!(s[0].3.ends_with("\n}"), "{head}");
    }
    let src = "class A { m(a: T): U {}\n n<T>() {}\n o() {} }";
    assert_eq!(kinds_of(&syms(src)), ["A", "o"]);
    assert_eq!(kinds_of(&flow_syms(src)), ["A", "m", "n", "o"]);
}

/// A look-ahead that comes to nothing is not repeated from the next line.
#[test]
fn failed_scans_are_linear() {
    for (unit, end) in [
        ("hook useA(): a |\n", ""),
        ("hook useA(): a.\n", ""),
        ("component A() renders a |\n", ""),
        ("component A() renders a.\n", ""),
        ("opaque a |\nhook useA(): b &\n", ""),
        ("const a = b => c +\n", "("),
        ("const a = b => c +\n(d) +\n", "("),
        ("interface$type$", ""),
        ("class A extends B<\n", ""),
        ("class A { m(): a |\n", ""),
    ] {
        let time = |n: usize| {
            let src = format!("// @flow\n{}{end}", unit.repeat(n / unit.len()));
            let t = std::time::Instant::now();
            JavaScriptExtractor.extract(&src);
            t.elapsed().as_secs_f64()
        };
        // Quadratic took 6 s and more for these in a release build.
        let took = time(400_000);
        assert!(took < 5.0, "{unit:?}: {took} s");
    }
}

/// Where a type stops when nothing separates it from what follows.
#[test]
fn a_flow_type_ends_before_the_next_statement() {
    for (ty, next) in [
        ("B", "\n[c] = d;"),
        ("B[]", "\n[c] = d;"),
        ("B", "\n{ c(); }"),
        ("B", "\ninterface { c: T }"),
        ("B", "\n(c)"),
        ("B", " c"),
        ("B", " * c"),
        ("B", ", c"),
        ("'b'", " 'c'"),
        ("1", "\n2"),
        ("B", "\nis = 1"),
        ("B", "\nextends"),
        ("B is C", "\nis(1)"),
        ("B is *", "\nc()"),
        ("B extends *", "\nc()"),
        ("renders B", "\nc()"),
        ("component() renders B", "\nc()"),
        ("renders* B", "\nc()"),
        ("renders? B", "\nc()"),
        ("component() renders* B", "\nc()"),
        ("component() renders? B", "\nc()"),
        ("component", "\nc()"),
        ("hook", "\nc()"),
        ("typeof", "\nc()"),
        ("keyof", " is c;\nd()"),
        ("*", "\nc()"),
        ("interface { a: T }", "\nc()"),
        ("interface extends B { a: T }", "\n{ c() }"),
        ("{ a: T }", "\n{ c() }"),
        ("a.b", "\nc()"),
        ("$A$B", " $C"),
        ("React$Node", "\n$C()"),
        ("B => C", "\nc()"),
        ("<T>(a: T) => B", "\nc()"),
        ("new () => B", "\nc()"),
        ("new <T>(a: T) => B", "\nc()"),
        ("import('b').C", "\nc()"),
        ("keyof { a: T }", "\nc()"),
        ("renders { a: T }", "\nc()"),
        ("component<T>(a: T)", "\nc()"),
        ("component<T>(a: T) renders {}", "\nc()"),
        ("hook <T>(a: T) => B", "\nc()"),
        ("component<T>", "\n(c)"),
        ("typeof import('b')", "\nc()"),
        ("new", "\nc()"),
        ("typeof is", "\nc()"),
        ("typeof as | B", "\nc()"),
    ] {
        let src = format!("type A = {ty}{next}");
        let s = flow_syms(&src);
        let want = match ty {
            "keyof" => "type A = keyof is c;".to_string(),
            _ => format!("type A = {ty}"),
        };
        assert_eq!(s.len(), 1, "{src}: {s:?}");
        assert_eq!(s[0].3, want, "{src}");
    }
    // The next declaration is found.
    for next in [
        "class B {}",
        "function B() {}",
        "interface B {}",
        "type B = C",
        "opaque type B",
    ] {
        for ty in ["T", "| T", "{}", "() => T", "'t'"] {
            let src = format!("type A = {ty}\n{next}");
            let names: Vec<_> = kinds(&src).into_iter().map(|s| s.0).collect();
            assert_eq!(names, ["A", "B"], "{src}");
        }
    }
    // `%checks` belongs to the header, with its predicate.
    for end in [
        "%checks",
        "%checks(a)",
        "boolean %checks",
        "boolean %checks(!a)",
    ] {
        let decl = format!("declare function f(a: T): {end}");
        assert!(
            flow_syms(&format!("{decl}\n(b);"))[0].3.starts_with(&decl),
            "{decl}"
        );
        assert_eq!(flow_syms(&format!("{decl};"))[0].3, format!("{decl};"));
    }
    assert!(flow_syms("function f(a): boolean % checked {}").is_empty());
    // Signatures of a declared class end the same way, and the next is found.
    let s =
        flow_syms("declare class A {\n  a(): T\n  b<U>(c: U): V;\n  d(): (e: T) => U,\n  f(): T }");
    let text: Vec<_> = s[1..].iter().map(|x| x.3.as_str()).collect();
    assert_eq!(
        text,
        ["a(): T", "b<U>(c: U): V;", "d(): (e: T) => U", "f(): T"]
    );
    // Without a return type there is no signature, and no name in `a ? b(c) : d`.
    assert!(flow_syms("declare class A { a(); b(): ; c() }")[1..].is_empty());
    assert!(flow_syms("class A { x = a ? b(c) : d\n e(): T }")[1..].is_empty());
}

/// A file may end, or a group close, after any token of a declaration.
#[test]
fn flow_declarations_may_break_off_anywhere() {
    for src in [
        "export opaque type A<T>: B = C; type D = { a: T } | $E;",
        "declare export function f<T>(a: T): boolean %checks(a); declare class A$B<T> extends C<{a: T}> { m<T>(a: T): U; n(): T }",
        "component A<T>(a: T) renders? B { } hook useA<T>(a: T): U { } declare component C(a: T) renders D;",
        "declare module 'm' { declare hook useB(): T; } interface A extends B<{a: T}> { }",
        "const f: T = async <T>(a: T): interface { a: T } => a; const g = function h<T>(a: T): U { };",
        "class A<T> extends B<T> { static async m<T>(a: T): U { } +a: T = b; get c(): T { } }",
        "type A = typeof a.b & (component(a: T) renders* B) | (hook (a: T) => implies a is T);",
    ] {
        let all = flow_syms(src);
        assert!(!all.is_empty());
        for (cut, _) in src.char_indices() {
            for (open, close) in [("", ""), ("a = [", "]"), ("a = () => {", "}"), ("class Z {", "}")] {
                flow_syms(&format!("{open}{}{close}", &src[..cut]));
            }
        }
        // Each declaration keeps its extent in a block.
        let inner = flow_syms(&format!("function z() {{ {src} }}"));
        assert_eq!(inner[1..], all[..], "{src}");
    }
}

const FLOW_PIECES: &[&str] = &[
    "type ",
    "opaque type ",
    "interface ",
    "component ",
    "hook ",
    "declare ",
    "export ",
    "module 'm' ",
    "class ",
    "function ",
    "const ",
    "async ",
    "static ",
    "get ",
    "A",
    "f",
    "$",
    "(",
    ")",
    "{",
    "}",
    "[",
    "]",
    "<",
    ">",
    ": ",
    " = ",
    " => ",
    "; ",
    ", ",
    "?",
    "|",
    "&",
    "+",
    "-",
    "*",
    "%checks",
    " is ",
    " extends ",
    "typeof ",
    "renders ",
    "implies ",
    "'s'",
    "\n",
    ".",
    "#",
    "@",
    "// c\n",
];

proptest! {
    /// Flow pieces in any order give nested spans on token edges, and the
    /// same symbols with the memos off.
    #[test]
    fn flow_soup_keeps_spans_valid(
        parts in proptest::collection::vec(proptest::sample::select(FLOW_PIECES), 0..40),
        flow in any::<bool>(),
    ) {
        let src = format!("{}{}", if flow { "// @flow\n" } else { "" }, parts.concat());
        let ex = JavaScriptExtractor.extract(&src);
        for s in &ex.symbols {
            prop_assert!(s.span.start < s.span.end && s.span.end as usize <= src.len(), "{:?}", src);
            prop_assert!(ex.tokens.iter().any(|t| t.span.start == s.span.start), "{:?}", src);
            prop_assert!(ex.tokens.iter().any(|t| t.span.end == s.span.end), "{:?}", src);
            prop_assert!(!s.name.is_empty());
        }
        assert_nested(&ex);
        prop_assert!(ex.symbols.windows(2).all(|w| w[0].span.start <= w[1].span.start), "{:?}", src);
        prop_assert_eq!(&ex.symbols, &without_memo(&JavaScriptExtractor, &src), "{}", src);
    }
}
