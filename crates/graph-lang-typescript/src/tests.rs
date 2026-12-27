use super::*;
use proptest::prelude::*;

type Sym = (String, SymbolKind, String, String);

fn syms(src: &str) -> Vec<Sym> {
    let ex = TypeScriptExtractor.extract(src);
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

/// How many symbols `keep_nested` dropped for `src` (#212).
fn drops(src: &str) -> usize {
    symbols_and_drops(&tokenize_with(src, TS_TOKENIZER)).1
}

/// `(name, span text)` of the `enum_member` symbols nested in `outer`; no
/// symbol is dropped as a partial overlap.
fn members_of(src: &str, outer: &str) -> Vec<(String, String)> {
    assert_eq!(drops(src), 0, "{src}");
    let ex = TypeScriptExtractor.extract(src);
    assert_nested(&ex);
    let o = ex
        .symbols
        .iter()
        .find(|s| s.name == outer)
        .expect("outer symbol")
        .span;
    ex.symbols
        .iter()
        .filter(|s| s.lang_kind.as_deref() == Some("enum_member"))
        .filter(|s| o.start <= s.span.start && s.span.end <= o.end)
        .map(|s| {
            assert_eq!(s.kind, SymbolKind::Constant, "{}", s.name);
            let text = src[s.span.start as usize..s.span.end as usize].to_string();
            (s.name.clone(), text)
        })
        .collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn enum_members_simple_trailing_comma_and_modifiers() {
    let want = pairs(&[("Red", "Red"), ("Green", "Green"), ("Blue", "Blue")]);
    for src in [
        "enum Color { Red, Green, Blue }",
        "enum Color { Red, Green, Blue, }",
        "export const enum Color { Red, Green, Blue }",
        "declare enum Color { Red, Green, Blue }",
        "export declare const enum Color {\n  Red, // r\n  /* g */ Green,\n  Blue,\n}\n",
    ] {
        assert_eq!(members_of(src, "Color"), want, "{src}");
    }
}

#[test]
fn enum_members_initializers_strings_and_computed() {
    let src = "enum E {\n  A = 1 << 2,\n  B = \"b, c\",\n  C = A | B,\n  D = f(1, 2),\n  E2 = `t${x}`,\n  'a-b' = 3,\n  \"q\" = 4,\n  ['k'] = 5,\n  F = (() => 1)(),\n}\n";
    assert_eq!(
        members_of(src, "E"),
        pairs(&[
            ("A", "A = 1 << 2"),
            ("B", "B = \"b, c\""),
            ("C", "C = A | B"),
            ("D", "D = f(1, 2)"),
            ("E2", "E2 = `t${x}`"),
            ("a-b", "'a-b' = 3"),
            ("q", "\"q\" = 4"),
            ("k", "['k'] = 5"),
            ("F", "F = (() => 1)()"),
        ])
    );
}

#[test]
fn enum_members_backtick_and_computed_non_string_names() {
    let src = "enum E { `t` = 1, [a + b] = 2, C }";
    assert_eq!(
        members_of(src, "E"),
        pairs(&[("t", "`t` = 1"), ("[a+b]", "[a + b] = 2"), ("C", "C")])
    );
}

#[test]
fn enum_members_type_assertions_and_semicolons() {
    let src = "enum E { A = x as Foo<B, C>, D = y satisfies Map<K, V>, F }";
    assert_eq!(
        members_of(src, "E"),
        pairs(&[
            ("A", "A = x as Foo<B, C>"),
            ("D", "D = y satisfies Map<K, V>"),
            ("F", "F"),
        ])
    );
    // A top-level `;` separates members like `,`.
    assert_eq!(
        members_of("enum E { A = 1; B; C, }", "E"),
        pairs(&[("A", "A = 1"), ("B", "B"), ("C", "C")])
    );
}

#[test]
fn enum_members_empty_and_nested() {
    assert!(members_of("enum E { }", "E").is_empty());
    assert!(members_of("enum E { , }", "E").is_empty());
    let src = "namespace N {\n  export enum Inner { X, Y = 2 }\n  export function f() { enum L { Z } }\n}\n";
    assert_eq!(
        members_of(src, "Inner"),
        pairs(&[("X", "X"), ("Y", "Y = 2")])
    );
    assert_eq!(members_of(src, "L"), pairs(&[("Z", "Z")]));
    let s = syms(src);
    assert_eq!(find(&s, "f").1, SymbolKind::Function);
    assert_eq!(find(&s, "N").1, SymbolKind::Module);
}

#[test]
fn enum_members_differing_by_case_are_distinct() {
    assert_eq!(
        members_of("enum E { A, a = 2 }", "E"),
        pairs(&[("A", "A"), ("a", "a = 2")])
    );
}

#[test]
fn enum_members_unbalanced_drop_the_rest() {
    // An unbalanced `(` leaves the enum's `{` unmatched: nothing is found.
    let s = syms("enum E { A, B = (2, C }");
    assert!(s.iter().all(|x| x.2 != "enum_member"), "{s:?}");
    // A stray closer inside the body ends the scan at that member.
    let s = syms("enum E { A, B = 2), C }");
    assert!(s.iter().all(|x| x.0 != "C"), "{s:?}");
    // An unclosed enum is not a symbol, and neither are its members.
    let s = syms("enum E { A, B");
    assert!(s.is_empty(), "{s:?}");
}

/// Every pair of spans nests or is disjoint (what the store requires).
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

/// #145: a type alias whose "type" is a declaration (`= class ... {}`)
/// stopped inside the declaration and partially overlapped its symbol.
#[test]
fn type_alias_never_ends_inside_a_declaration() {
    for src in [
        "type class = class class { }",
        "type A = class B { }",
        "type A = interface B { }",
        "type A = enum B { }",
        "type A = function f() { }",
        "type A = B | class C { }",
        "class type class = { } ;",
        "class type A = { } ;",
        "class interface A { } ;",
        "class enum A { } ;",
        "class module A { } ;",
    ] {
        assert_nested(&TypeScriptExtractor.extract(src));
    }
    // Real aliases are unaffected.
    let s = syms("type A = B | C;");
    assert_eq!(find(&s, "A").3, "type A = B | C;");
}

fn inside(s: &[Sym], outer: &str, inner: &str, src: &str) -> bool {
    let (o, i) = (&find(s, outer).3, &find(s, inner).3);
    let (os, is) = (src.find(o.as_str()).unwrap(), src.find(i.as_str()).unwrap());
    os <= is && is + i.len() <= os + o.len()
}

const SRC: &str = r#"import { Injectable } from '@angular/core';

export interface User<T = string> extends Base {
  id: T;
  greet(): void;
}

export type Id = string | number;
type Handler<E> = (event: E) => void;
type Shape =
  | { kind: 'circle'; r: number }
  | { kind: 'square'; s: number };

export const enum Color { Red = 'r', Green = 'g' }

declare module "express" {
  interface Request { user?: User }
}

export namespace Acme.Billing {
  export function total<T extends { n: number }>(items: T[]): number {
    return 0;
  }
}

@Injectable({ providedIn: 'root' })
export abstract class Repo<T> implements Store<T> {
  @Input() name: string;
  private readonly cache = new Map<string, T>();
  static count: number = 0;
  optional?: boolean
  readonly: boolean;

  constructor(private http: HttpClient) {}

  abstract find(id: string): Promise<T>;

  public async load<K>(key: K): Promise<T | undefined> {
    function inner(): void {}
    return undefined;
  }

  get size(): number { return 0; }
}

export const add = (a: number, b: number): number => a + b;
const typed: Handler<string> = (e) => {};
declare function fetchAll(url: string): Promise<void>;
"#;

#[test]
fn declarations() {
    let s = syms(SRC);
    let k = |n: &str| {
        let x = find(&s, n);
        (x.1, x.2.as_str())
    };
    assert_eq!(k("User"), (SymbolKind::Type, "interface"));
    assert_eq!(k("Id"), (SymbolKind::Type, "type"));
    assert_eq!(k("Handler"), (SymbolKind::Type, "type"));
    assert_eq!(k("Shape"), (SymbolKind::Type, "type"));
    assert_eq!(k("Color"), (SymbolKind::Type, "enum"));
    assert_eq!(k("express"), (SymbolKind::Module, "module"));
    assert_eq!(k("Request"), (SymbolKind::Type, "interface"));
    assert_eq!(k("Acme.Billing"), (SymbolKind::Module, "namespace"));
    assert_eq!(k("total"), (SymbolKind::Function, "function"));
    assert_eq!(k("Repo"), (SymbolKind::Type, "abstract_class"));
    assert_eq!(k("name"), (SymbolKind::Variable, "field"));
    assert_eq!(k("cache"), (SymbolKind::Variable, "field"));
    assert_eq!(k("count"), (SymbolKind::Variable, "field"));
    assert_eq!(k("optional"), (SymbolKind::Variable, "field"));
    assert_eq!(k("readonly"), (SymbolKind::Variable, "field"));
    assert_eq!(k("constructor"), (SymbolKind::Method, "constructor"));
    assert_eq!(k("find"), (SymbolKind::Method, "method"));
    assert_eq!(k("load"), (SymbolKind::Method, "method"));
    assert_eq!(k("inner"), (SymbolKind::Function, "function"));
    assert_eq!(k("size"), (SymbolKind::Method, "get"));
    assert_eq!(k("add"), (SymbolKind::Function, "arrow_fn"));
    assert_eq!(k("typed"), (SymbolKind::Function, "arrow_fn"));
    assert_eq!(k("fetchAll"), (SymbolKind::Function, "function"));
    assert_eq!(k("Red"), (SymbolKind::Constant, "enum_member"));
    assert_eq!(find(&s, "Red").3, "Red = 'r'");
    // Interface members, decorators, imports are not symbols.
    for n in ["id", "greet", "Injectable", "Input", "user"] {
        assert!(s.iter().all(|x| x.0 != n), "{n} is a symbol: {s:#?}");
    }
    // Spans.
    assert!(find(&s, "User")
        .3
        .starts_with("export interface User<T = string>"));
    assert!(find(&s, "User").3.ends_with("greet(): void;\n}"));
    assert_eq!(find(&s, "Id").3, "export type Id = string | number;");
    assert_eq!(
        find(&s, "Handler").3,
        "type Handler<E> = (event: E) => void;"
    );
    assert!(find(&s, "Shape").3.ends_with("s: number };"));
    assert_eq!(
        find(&s, "Color").3,
        "export const enum Color { Red = 'r', Green = 'g' }"
    );
    assert!(find(&s, "express")
        .3
        .starts_with("declare module \"express\" {"));
    let repo = &find(&s, "Repo").3;
    assert!(repo.starts_with("export abstract class Repo<T>"), "{repo}");
    assert_eq!(find(&s, "name").3, "name: string;");
    assert_eq!(
        find(&s, "cache").3,
        "private readonly cache = new Map<string, T>();"
    );
    assert_eq!(find(&s, "count").3, "static count: number = 0;");
    assert_eq!(find(&s, "optional").3, "optional?: boolean");
    assert_eq!(find(&s, "find").3, "abstract find(id: string): Promise<T>;");
    assert!(find(&s, "load")
        .3
        .starts_with("public async load<K>(key: K): Promise<T | undefined> {"));
    assert_eq!(
        find(&s, "add").3,
        "export const add = (a: number, b: number): number => a + b;"
    );
    assert_eq!(
        find(&s, "fetchAll").3,
        "declare function fetchAll(url: string): Promise<void>;"
    );
    // Nesting.
    assert!(inside(&s, "Acme.Billing", "total", SRC));
    assert!(inside(&s, "express", "Request", SRC));
    assert!(inside(&s, "Repo", "load", SRC));
    assert!(inside(&s, "load", "inner", SRC));
}

#[test]
fn member_accesses_and_identifiers_named_like_keywords() {
    let s = syms("const type = 1;\nlet module = x.module;\nfoo.namespace = 2;\nobj.type = 3;\nlet enum_ = interface_;\n");
    assert!(s.is_empty(), "{s:#?}");
}

#[test]
fn javascript_behaviour_is_kept() {
    let src = "export default class Cart extends Base {\n  #items = [];\n  static create() { return 1; }\n}\nconst sq = x => x * x\n";
    let s = syms(src);
    assert_eq!(find(&s, "Cart").2, "class");
    assert_eq!(find(&s, "create").1, SymbolKind::Method);
    assert_eq!(find(&s, "#items").2, "field");
    assert_eq!(find(&s, "sq").3, "const sq = x => x * x");
}

#[test]
fn bom_and_non_ascii_positions() {
    let src = "\u{feff}interface Ü {\n  x: 1\n}\nclass Ä {\n  é: number;\n}";
    let ex = TypeScriptExtractor.extract(src);
    let f = ex.symbols.iter().find(|s| s.name == "é").unwrap();
    assert_eq!((f.span.start_line, f.span.start_col), (5, 3));
    assert_eq!(
        &src[f.span.start as usize..f.span.end as usize],
        "é: number;"
    );
    assert_eq!(ex.symbols[0].name, "Ü");
    assert_eq!(ex.symbols[0].span.start_col, 1);
}

#[test]
fn malformed_input_degrades() {
    for src in [
        "interface A {",
        "type A<T = ;",
        "type = ",
        "namespace {",
        "declare module \"x",
        "module 'é",
        "enum E {",
        "class A<T { }",
        "class A { m(): { }",
        "function f<T(",
        "const f = <T>(",
        "abstract class",
        "[",
        "",
    ] {
        let ex = TypeScriptExtractor.extract(src);
        assert!(!ex.has_errors, "{src}");
        assert_nested(&ex);
    }
}

proptest! {
    #[test]
    fn token_soup_keeps_spans_valid(
        parts in proptest::collection::vec(
            prop_oneof![
                Just("class"), Just("interface"), Just("type"), Just("enum"), Just("namespace"),
                Just("module"), Just("abstract"), Just("function"), Just("const"), Just("A"),
                Just("B"), Just("{"), Just("}"), Just("("), Just(")"), Just("["), Just("]"),
                Just(";"), Just("="), Just(">"), Just("<"), Just(":"), Just("|"), Just("=>"),
                Just("@"), Just("?"), Just(","), Just("\"s\""), Just("//c\n"), Just("\n"),
                Just("export"), Just("declare"), Just("default"), Just("let"), Just("x"),
                Just("."), Just("async"),
            ],
            0..40,
        )
    ) {
        let src = parts.join(" ");
        let ex = TypeScriptExtractor.extract(&src);
        prop_assert!(!ex.has_errors);
        for s in &ex.symbols {
            prop_assert!(s.span.start < s.span.end && s.span.end as usize <= src.len());
            prop_assert!(ex.tokens.iter().any(|t| t.span.start == s.span.start));
            prop_assert!(ex.tokens.iter().any(|t| t.span.end == s.span.end));
            prop_assert!(!s.name.is_empty());
        }
        assert_nested(&ex);
        prop_assert_eq!(drops(&src), 0, "{}", src);
    }
}

proptest! {
    /// #203: whole declaration fragments in any order, some left open (a
    /// trailing `|`, `&`, `=`), joined by newlines, never produce spans the
    /// store would reject.
    #[test]
    fn declaration_fragments_keep_spans_valid(
        parts in proptest::collection::vec(
            prop_oneof![
                Just("type A = B |"), Just("type A = B &"), Just("type A ="), Just("type A = B;"),
                Just("type A<T> = (x: T) =>"), Just("export"), Just("declare"), Just("default"),
                Just("export const enum E { X }"), Just("const enum E { X }"),
                Just("declare module \"m\" { }"), Just("namespace N.M { }"),
                Just("declare namespace N { }"), Just("export interface I { a: T }"),
                Just("abstract class K { m(): void; f: T | }"), Just("class C { x: A |"),
                Just("export function f(): T |"), Just("}"), Just("{"), Just("const f = (): T =>"),
                Just("declare function g(): void;"), Just("export default class D { }"),
            ],
            0..12,
        )
    ) {
        let src = parts.join("\n");
        assert_nested(&TypeScriptExtractor.extract(&src));
        // #212/#213: the overlap filter is a safety net; the scanners must
        // not need it, even with fragments left open.
        prop_assert_eq!(drops(&src), 0, "{}", src);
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
    for (open, close) in [
        ("class A { m(): void {", "} }"),
        ("const f = (): void => {", "};"),
        ("namespace N {", "}"),
    ] {
        for balanced in [true, false] {
            let mut src = open.repeat(n);
            if balanced {
                src.push_str(&close.repeat(n));
            }
            let ex = on_small_stack(move || TypeScriptExtractor.extract(&src));
            if balanced {
                assert!(!ex.symbols.is_empty(), "{open}");
                assert_eq!(ex.symbols[0].span.start, 0);
            }
        }
    }
}

#[test]
fn keyword_member_accesses_and_arrow_params_are_not_declarations() {
    // `.module` / `.namespace` / `.interface` / `.enum` / `.type` followed by
    // what would otherwise complete a declaration.
    for src in [
        "obj.module\nfoo { }\n",
        "obj.namespace\nfoo { }\n",
        "obj.interface\nFoo { }\n",
        "obj.enum\nE { }\n",
        "obj.type\nT = 1;\n",
        // `type X =>`: an arrow, not a type alias.
        "let a = type\nb => b;\n",
    ] {
        let s = syms(src);
        assert!(
            s.iter().all(|x| !matches!(
                x.2.as_str(),
                "module" | "namespace" | "interface" | "enum" | "type"
            )),
            "{src}: {s:#?}"
        );
    }
}

#[test]
fn overload_signatures_without_semicolons() {
    let src = "class C {\n  m(a: string): void\n  m(a: number): void\n  m(a) { return a; }\n}\n";
    let s = syms(src);
    let ms: Vec<_> = s
        .iter()
        .filter(|x| x.0 == "m")
        .map(|x| (x.1, x.3.as_str()))
        .collect();
    assert_eq!(
        ms,
        [
            (SymbolKind::Method, "m(a: string): void"),
            (SymbolKind::Method, "m(a: number): void"),
            (SymbolKind::Method, "m(a) { return a; }"),
        ]
    );
}

/// #143: JavaScript's reserved words are classed `keyword` in TypeScript;
/// TypeScript's contextual words (`type`, `interface`) and a property name
/// (`x.import`) stay identifiers.
#[test]
fn keywords_are_classed_keyword() {
    use graph_core::TokenClass;
    let src = "export interface I { a: number }\ntype T = string;\nconst x = y.import;";
    let toks = TypeScriptExtractor.extract(src).tokens;
    let class = |text: &str| {
        toks.iter()
            .filter(|t| t.text == text)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    assert_eq!(class("export"), [TokenClass::Keyword]);
    assert_eq!(class("const"), [TokenClass::Keyword]);
    assert_eq!(class("interface"), [TokenClass::Identifier]);
    assert_eq!(class("type"), [TokenClass::Identifier]);
    assert_eq!(class("import"), [TokenClass::Identifier]);
    assert!(TypeScriptExtractor
        .version()
        .starts_with("typescript-scan-8+kw1+em1+deep1+tok"));
}

/// Review of #164: interface and type-literal members with reserved names
/// (after `;`, optional `?:`) and methods with a return type are names.
#[test]
fn keyword_classing_members() {
    use graph_core::TokenClass::{Identifier as I, Keyword as K};
    let classes = |src: &str, word: &str| {
        TypeScriptExtractor
            .extract(src)
            .tokens
            .iter()
            .filter(|t| t.text == word)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        classes("interface I { a: T; default?: U; }", "default"),
        [I]
    );
    assert_eq!(classes("type T = { a: 1; new: 2 };", "new"), [I]);
    assert_eq!(
        classes("class A { delete(): boolean { return true; } }", "delete"),
        [I]
    );
    assert_eq!(
        classes("class A { delete(): boolean { return true; } }", "return"),
        [K]
    );
    assert_eq!(classes("switch (x) { default: break; }", "default"), [K]);
}

/// #203: a type alias left open by a trailing operator read the next
/// statement's `export` / `declare` as a type operand, so its span ended
/// inside the declaration whose span starts at that word.
#[test]
fn type_alias_stops_before_the_next_statement() {
    for (src, alias) in [
        ("type A = B |\nexport class K { }\n", "type A = B |"),
        ("type A = B |\ndeclare module \"m\" { }\n", "type A = B |"),
        ("type A = B &\ndeclare namespace N { }\n", "type A = B &"),
        ("type A = B |\nexport const enum E { }\n", "type A = B |"),
        ("type A = B |\nabstract class K { }\n", "type A = B |"),
        ("type A = B |\nnamespace N { }\n", "type A = B |"),
        ("type A = B |\nimport x from \"y\";\n", "type A = B |"),
        ("type A = B |\nasync function f() { }\n", "type A = B |"),
        ("type A = B |\ntype C = D;\n", "type A = B |"),
    ] {
        let s = syms(src);
        assert_eq!(find(&s, "A").3, alias, "{src}");
    }
    // Contextual words are still types where no name follows them.
    let s = syms("type A = B | declare;\ntype M = module | type;\n");
    assert_eq!(find(&s, "A").3, "type A = B | declare;");
    assert_eq!(find(&s, "M").3, "type M = module | type;");
    // Property names and import types are not statements.
    for alias in [
        "type P = React.default;",
        "type Q = x.const | y.export;",
        "type I = import(\"./m\").T;",
        "type J = typeof import(\"./m\");",
        "type K = A | import(\"./m\").T;",
    ] {
        let name = &alias[5..6];
        assert_eq!(find(&syms(alias), name).3, alias);
    }
}

/// #212/#213: the overlap filter's drops are visible to tests, and the
/// shapes the fragment proptest found no longer need it: an arrow body or
/// a field initializer stops before a word that opens the next statement.
#[test]
fn known_overlap_drops_are_counted() {
    assert_eq!(drops("type A = B;\nclass C { m(): void {} }"), 0);
    for src in [
        "const f = (): T =>\nexport\ntype A = B |",
        "class C { x: A |\ntype A = B |\ndefault\n}",
        "const f = () => x |\nexport\ntype A = B;",
        "const f = (): T =>\ndeclare\ntype A = B;",
        "class C { x = a |\n@dec\nm() {} }",
        "class C { x: A |\ntype A = B |\ndeclare\n{\n}\n}",
    ] {
        assert_eq!(drops(src), 0, "{src}");
        syms(src);
    }
    // The alias keeps its span; the arrow with no body is not a symbol.
    let s = syms("const f = (): T =>\nexport\ntype A = B |");
    assert_eq!(find(&s, "A").3, "export\ntype A = B |");
    assert!(s.iter().all(|x| x.0 != "f"), "{s:#?}");
    // The stray field stops before `default`.
    let s = syms("class C { x: A |\ntype A = B |\ndefault\n}");
    assert_eq!(find(&s, "x").3, "x: A |");
    // Async arrows are still arrows.
    let s = syms("const f = () => async () => 1;");
    assert_eq!(find(&s, "f").3, "const f = () => async () => 1;");
}

/// #213: `abstract new` constructor types, generic function types and a
/// decorator after an open alias.
#[test]
fn constructor_generic_and_decorator_types() {
    for (src, name, text) in [
        (
            "type U = abstract new () => X;",
            "U",
            "type U = abstract new () => X;",
        ),
        (
            "type F = <const T>(x: T) => T;",
            "F",
            "type F = <const T>(x: T) => T;",
        ),
        ("type G = <T>(x: T) => T;", "G", "type G = <T>(x: T) => T;"),
        ("type L = Array<T>;", "L", "type L = Array<T>;"),
        (
            "const v: abstract new () => X = () => null;",
            "v",
            "const v: abstract new () => X = () => null;",
        ),
        ("type A = B |\n@dec\nexport class K {}", "A", "type A = B |"),
    ] {
        let s = syms(src);
        assert_eq!(find(&s, name).3, text, "{src}");
    }
    let s = syms("type A = B |\n@dec\nexport class K {}");
    assert_eq!(find(&s, "K").3, "export class K {}");
    // `abstract class` is still a declaration after an open alias.
    let s = syms("type A = B |\nabstract class K { }\n");
    assert_eq!(find(&s, "A").3, "type A = B |");
}

/// Review of #213: statement words used as operands (`as const`,
/// `import.meta`, identifiers named `let`/`type`/...) do not end a type, an
/// arrow body or a field initializer.
#[test]
fn statement_words_as_operands_do_not_end_expressions() {
    for (src, name, text) in [
        (
            "class F { arr = [1, 2] as const; m() {} }",
            "arr",
            "arr = [1, 2] as const;",
        ),
        (
            "class F { h = () => ({ a: 1 }) as const; }",
            "h",
            "h = () => ({ a: 1 }) as const;",
        ),
        (
            "const g = () => [1] as const;",
            "g",
            "const g = () => [1] as const;",
        ),
        (
            "const s = () => x satisfies const;",
            "s",
            "const s = () => x satisfies const;",
        ),
        (
            "const u = x => import.meta.url;",
            "u",
            "const u = x => import.meta.url;",
        ),
        (
            "class F { u = import.meta.url; }",
            "u",
            "u = import.meta.url;",
        ),
        (
            "const i = () => import(\"m\");",
            "i",
            "const i = () => import(\"m\");",
        ),
        ("class F { v = typeof let; }", "v", "v = typeof let;"),
        ("class F { w = a.default; }", "w", "w = a.default;"),
        ("class F { t = type; }", "t", "t = type;"),
        (
            "class F { n = module.exports; }",
            "n",
            "n = module.exports;",
        ),
        ("class F { d = declare; }", "d", "d = declare;"),
        ("class F { a = abstract; }", "a", "a = abstract;"),
        ("const k = () => async;", "k", "const k = () => async;"),
        (
            "type C = <const T>(x: T) => T;",
            "C",
            "type C = <const T>(x: T) => T;",
        ),
        (
            "const p: X<const> = () => 1;",
            "p",
            "const p: X<const> = () => 1;",
        ),
    ] {
        let s = syms(src);
        assert_eq!(find(&s, name).3, text, "{src}");
        assert_no_wrong_symbols(&s, src);
    }
    // Real statements still end an open expression.
    let s = syms("class C { x = a |\nexport\n}\nexport const y = 1;");
    assert_eq!(find(&s, "x").3, "x = a |");
}

/// No symbol is named after a statement or declaration word, and every
/// field ends at its `;` or at the end of a line.
fn assert_no_wrong_symbols(s: &[Sym], src: &str) {
    for (name, _, lang, text) in s {
        assert!(
            ![
                "export",
                "import",
                "default",
                "const",
                "let",
                "var",
                "declare",
                "abstract",
                "namespace",
                "module",
                "type",
                "async",
                "as"
            ]
            .contains(&name.as_str()),
            "{src}: wrong symbol {name}"
        );
        if lang == "field" {
            let rest = &src[src.find(text.as_str()).unwrap() + text.len()..];
            assert!(
                text.ends_with(';') || rest.is_empty() || rest.starts_with(['\n', '\r', ' ', '}']),
                "{src}: field {text:?} ends mid-line"
            );
        }
    }
}

proptest! {
    /// Fields and arrows built from statement words used as operands keep
    /// their full spans and never give a symbol named after the word.
    #[test]
    fn operand_words_keep_full_spans(
        word in prop_oneof![
            Just("const"), Just("import.meta"), Just("default"), Just("let"), Just("var"),
            Just("type"), Just("module"), Just("namespace"), Just("declare"), Just("abstract"),
            Just("async"), Just("export"),
        ],
        lead in prop_oneof![Just("x as "), Just("y satisfies "), Just("typeof "), Just("a."), Just("a?.")],
    ) {
        let src = format!("class F {{ f = {lead}{word}; m() {{}} }}\nconst g = () => {lead}{word};");
        let s = syms(&src);
        prop_assert_eq!(&find(&s, "f").3, &format!("f = {lead}{word};"));
        prop_assert_eq!(&find(&s, "g").3, &format!("const g = () => {lead}{word};"));
        assert_no_wrong_symbols(&s, &src);
    }
}

/// Every pair of symbols either nests or is disjoint, and none is dropped
/// as a partial overlap.
fn assert_no_overlap(src: &str) {
    assert_eq!(drops(src), 0, "{src}");
    let ex = TypeScriptExtractor.extract(src);
    for a in &ex.symbols {
        for b in &ex.symbols {
            let (x, y) = (a.span, b.span);
            let disjoint = x.end <= y.start || y.end <= x.start;
            let nested =
                (x.start <= y.start && y.end <= x.end) || (y.start <= x.start && x.end <= y.end);
            assert!(disjoint || nested, "{src}: {} overlaps {}", a.name, b.name);
        }
    }
}

/// Story 64 (#266): a decorator before a class member does not eat the
/// member's name, after a field without a semicolon or after a method body.
#[test]
fn decorated_methods_are_found() {
    let src = "class I { f = 1\n  @dec m() {} }";
    assert_no_overlap(src);
    let s = syms(src);
    // #265 regression: `f` stays a field that ends before `@dec`.
    assert_eq!(find(&s, "f").1, SymbolKind::Variable);
    assert_eq!(find(&s, "f").2, "field");
    assert_eq!(find(&s, "f").3, "f = 1");
    assert_eq!(find(&s, "m").1, SymbolKind::Method);
    assert_eq!(find(&s, "m").3, "m() {}");
    assert!(s.iter().all(|x| x.0 != "dec"), "{s:#?}");

    let src = "class C { @dec() m(...) {} @log n() {} }";
    assert_no_overlap(src);
    let s = syms(src);
    assert_eq!(find(&s, "m").1, SymbolKind::Method);
    assert_eq!(find(&s, "m").3, "m(...) {}");
    assert_eq!(find(&s, "n").1, SymbolKind::Method);
    assert_eq!(find(&s, "n").3, "n() {}");
    let start = src.find("n() {}").unwrap() as u64;
    let n = TypeScriptExtractor
        .extract(src)
        .symbols
        .into_iter()
        .find(|x| x.name == "n")
        .unwrap();
    assert_eq!((n.span.start as u64, n.span.end as u64), (start, start + 6));
    assert_eq!((n.span.start_line, n.span.start_col), (1, start as u32 + 1));
    assert!(s.iter().all(|x| x.0 != "log"), "{s:#?}");

    // Dotted, called and stacked decorators, fields and accessors.
    let src = "class D {\n  @a.b.c(1) @d x = 2;\n  @e get y() { return 1 }\n  @f.g z(): void {}\n}";
    assert_no_overlap(src);
    let s = syms(src);
    assert_eq!(find(&s, "x").3, "x = 2;");
    assert_eq!(find(&s, "y").2, "get");
    assert_eq!(find(&s, "y").3, "get y() { return 1 }");
    assert_eq!(find(&s, "z").3, "z(): void {}");
    for bad in ["a", "b", "c", "d", "e", "g"] {
        assert!(s.iter().all(|x| x.0 != bad), "{bad}: {s:#?}");
    }
}

#[test]
fn decorated_members_review_regressions() {
    let cases = [
        ("class C { @dec<T>() m() {} }", "m", "m() {}"),
        ("class C { @dec({a: {b: 1}}) m() {} }", "m", "m() {}"),
        (
            "class C { m(@inject() x: number) {} n() {} }",
            "m",
            "m(@inject() x: number) {}",
        ),
        (
            "class C { @dec static async m() {} }",
            "m",
            "static async m() {}",
        ),
        ("class C { @dec #p() {} }", "#p", "#p() {}"),
        (
            "abstract class C { @dec abstract m(): void; }",
            "m",
            "abstract m(): void;",
        ),
        ("class C {\n  @dec\n  // note\n  m() {}\n}", "m", "m() {}"),
    ];
    for (src, name, text) in cases {
        assert_no_overlap(src);
        let s = syms(src);
        let hit = s.iter().find(|x| x.0 == name);
        let hit = hit.unwrap_or_else(|| panic!("{src}: no {name} in {s:#?}"));
        assert_eq!(hit.1, SymbolKind::Method, "{src}: {s:#?}");
        assert_eq!(hit.3, text, "{src}: {s:#?}");
        for bad in ["dec", "inject", "T", "a", "b", "x"] {
            assert!(s.iter().all(|x| x.0 != bad), "{src}: {bad} in {s:#?}");
        }
    }
    // The parameter decorator does not hide the next method.
    let s = syms("class C { m(@inject() x: number) {} n() {} }");
    assert_eq!(find(&s, "n").3, "n() {}");
}

/// At most `MAX_DEPTH` symbols nest, and what follows a deeper nest is found, in
/// the right declaration (#463).
#[test]
fn symbols_nest_to_a_limit() {
    for (open, close) in [
        ("namespace a { ", "} "),
        ("interface a { b: { ", "} } "),
        ("type a = { b: ", "}; "),
        ("function a() { ", "} "),
        ("const a = () => { ", "}; "),
    ] {
        for n in [MAX_DEPTH - 2, MAX_DEPTH - 1, MAX_DEPTH, 3 * MAX_DEPTH] {
            let src = format!(
                "namespace outer {{ {}{}enum w {{ b }} }} type z = 1;",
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

/// Flow's own declarations and types (#470) are for `.js` files: nothing here
/// reads them, and each TypeScript declaration is one symbol.
#[test]
fn flow_syntax_is_not_read() {
    let names = |src: &str| syms(src).into_iter().map(|s| s.0).collect::<Vec<_>>();
    assert_eq!(names("type A = B;\ninterface C {}\n"), ["A", "C"]);
    assert_eq!(names("declare module 'm' { type A = B; }\n"), ["m", "A"]);
    assert!(names("component A(b: T) { }\nhook useA(b: T) { }\nopaque type;\n").is_empty());
    assert_eq!(
        names("class A { m(a: T): boolean %checks { } }\n"),
        ["A", "m"]
    );
    // `declare` on a line of its own is an expression, as TypeScript reads it.
    let s = syms("declare\nfunction f(): T;\n");
    assert_eq!(s[0].3, "function f(): T;");
}

/// Symbols past the limit are not partial overlaps, so not counted as such.
#[test]
fn symbols_past_the_limit_do_not_count_as_drops() {
    let n = 3 * MAX_DEPTH;
    let nest = format!("{}{}", "namespace a { ".repeat(n), "} ".repeat(n));
    let (found, dropped) = symbols_and_drops(&tokenize_with(&nest, TS_TOKENIZER));
    assert_eq!((found.len(), dropped), (MAX_DEPTH, 0));
}

/// #475: a class header ends before an enum, or both would claim its body.
#[test]
fn repeated_keywords_do_not_overlap() {
    for (src, want) in [
        (
            "class class ] enum class { default class ; ; }",
            &["class", "default"][..],
        ),
        (
            "class export enum export { function class ; }",
            &["export", "function"],
        ),
        ("class A enum B { default c ; }", &["B", "default"]),
        ("class A ] { b; }", &[]),
        ("class A interface", &[]),
        ("interface A; { b: C }", &[]),
        (
            "const f = a => interface A export function g() {}",
            &["f", "g"],
        ),
        ("interface A extends B\nclass C {}", &["C"]),
        ("interface A interface B { c: D }", &["B"]),
        ("interface A = { b: C }", &[]),
        ("type A<B; C> = D;", &[]),
        ("interface A<B; C> { d: E }", &[]),
        ("class A ) { b; }", &[]),
        ("class A type B = { c: D } | E;", &["B"]),
        ("type A = is type B = C", &["A"]),
        ("class A interface B < () {} a => function g() {}", &["g"]),
        ("class A interface B { c: D }", &["B"]),
    ] {
        assert_no_overlap(src);
        let names: Vec<_> = syms(src).into_iter().map(|s| s.0).collect();
        assert_eq!(names, want, "{src}");
    }
    for src in [
        "class A extends B<() => void> {}",
        "class A extends B<(c: D[]) => void, E> implements F {}",
        "class A<T = B> extends C {}",
        "class A extends b.enum {}",
        "class A extends b.interface<C> {}",
        "class A implements interface {}",
        "interface A extends B<(c: D) => { e: F }> { g: H }",
        "interface A<B = () => void> extends C<{ d: E }> { f: G }",
        "interface A extends B > C { d: E }",
        "interface A extends b.class, b.import<C> { d: E }",
        "interface A extends B(C)[D] { e: F }",
        "type A<B extends () => void = () => void> = C<B>;",
        "type A = <\nconst B>(c: B) => D;",
    ] {
        assert_eq!(syms(src)[0].3, src);
    }
}

/// #475: between the members of a class, `interface` and the like are names.
#[test]
fn class_members_are_no_declarations() {
    for (src, want) in [
        (
            "class satisfies { async export \ninterface function g() {}export } ",
            &["satisfies", "export", "g", "export"][..],
        ),
        (
            "class export { class = interface default { } }",
            &["export", "class"],
        ),
        (
            "class component { interface I < T = ( ) > { } enum }",
            &["component", "T"],
        ),
        (
            "class A { enum\n enum B { c } }",
            &["A", "enum"],
        ),
        (
            "class A { x\n namespace\n B\n { } y() {} }",
            &["A", "x", "namespace", "B", "y"],
        ),
        // The class before them lacks its `}`.
        (
            "module M { class C { x = {}\n enum E { a }\n interface I { }\n y; namespace N { } }",
            &["C", "x", "E", "a", "I", "y", "N"],
        ),
        ("class C { x = {} enum E { a } }", &["C", "x"]),
        ("class C { x = {}\n enum E\n { a } }", &["C", "x", "E"]),
        ("class C { module 'm' { } y }", &["C", "y"]),
        // Decorators.
        ("class C { @type a = (), b }", &["C", "a"]),
        ("class C { @module b { } @enum c() {} }", &["C", "c"]),
        // A type alias there is one, and no member starts in its type.
        ("class C { type A = get export }", &["C", "A", "export"]),
        ("class C { type A<B> = static export; c }", &["C", "A", "export", "c"]),
        ("class C { type A = B; c() {} }", &["C", "A", "c"]),
        ("class C { enum }", &["C", "enum"]),
        // Deeper in the class they are declarations, and after it.
        (
            "class A { m() { interface B {} enum C { d } } x = () => { interface E {} } }\ninterface F {}",
            &["A", "m", "B", "C", "d", "x", "E", "F"],
        ),
        (
            "abstract class A { m() { class B { n() {} } interface C {} } }",
            &["A", "m", "B", "n", "C"],
        ),
    ] {
        assert_no_overlap(src);
        let names: Vec<_> = syms(src).into_iter().map(|s| s.0).collect();
        assert_eq!(names, want, "{src}");
    }
}

/// `E$1` is three tokens; what follows it is found.
#[test]
fn classes_with_a_dollar_in_their_name() {
    for class in [
        "class E$1<T = string> {\n m() {}\n}",
        "export class E$<T = {}> extends B<T> { m() {} }",
        "declare class E$1<T extends string = string> { m(): void; }",
        "abstract class E$1$2<T = () => void> { m() {} }",
        "class E$1 extends B$<C> { m() {} }",
    ] {
        let s = syms(&format!("{class}\nfunction g() {{}}"));
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        let name = class.split("class ").nth(1).unwrap();
        let name = name.split(['<', ' ']).next().unwrap();
        assert_eq!(names, [name, "m", "g"], "{class}");
        assert_eq!(s[0].3, class);
    }
    let src = "interface E$1<T = string> extends B$<T> { a: T }";
    assert_eq!(syms(src)[0].0, "E$1");
    assert_eq!(syms(src)[0].3, src);
}

/// A member named like a declaration word does not hide the next declaration.
#[test]
fn declarations_after_members_named_like_keywords() {
    for word in [
        "class",
        "type",
        "interface",
        "enum",
        "namespace",
        "function",
    ] {
        for decl in [
            "enum Q { A, B = 1 }",
            "interface Q {}",
            "type Q = R;",
            "namespace Q {}",
        ] {
            for dot in [".", "?."] {
                let s = syms(&format!("x = a{dot}{word}\n{decl}"));
                assert_eq!(find(&s, "Q").3, decl, "{word}");
            }
        }
    }
}

/// `const` after a `<` modifies a type parameter and starts no statement.
#[test]
fn a_const_type_parameter_starts_no_statement() {
    let src = "const f = () => <const T>(x: T) => x;";
    assert_eq!(find(&syms(src), "f").3, src);
}

/// Text in JSX in a template hides nothing.
#[test]
fn jsx_text_in_templates_hides_nothing() {
    for code in [
        "render(<p>don't</p>)",
        "<a>http://x.y</a>",
        "<a>5\" disk</a>",
        "<a>'</a>, <b>it's</b>",
        "x > /[\"']/.exec(z)",
    ] {
        let src = format!(
            "function f() {{ return `${{{code}}}`; }}\nfunction g() {{}}\nconst t = `a }} b`;"
        );
        let names: Vec<_> = syms(&src).into_iter().map(|s| s.0).collect();
        assert_eq!(names, ["f", "g"], "{code}");
    }
}

/// A modifier in the type of an alias in a class is no part of a member.
#[test]
fn an_alias_in_a_class_ends_before_the_next_member() {
    for alias in ["type A = static", "type A<B> = static"] {
        let s = syms(&format!("class C {{ {alias} export; c }}"));
        assert_eq!(find(&s, "A").3, alias);
        assert_eq!(find(&s, "export").3, "export;");
    }
}

/// A `{` on the line after `enum E` in a class leaves two fields.
#[test]
fn an_enum_in_a_class_is_on_one_line() {
    let s = syms("class C { x;\n enum E\n { a } }");
    assert_eq!(find(&s, "E").2, "field");
    let s = syms("class C { x;\n enum E { a } }");
    assert_eq!(find(&s, "E").2, "enum");
}

/// Nor are they between the members of an enum, and a declaration in an
/// initializer is part of its member.
#[test]
fn enum_members_are_no_declarations() {
    for (src, want) in [
        (
            "enum A { static class B , () {} }",
            &["A", "static", "B"][..],
        ),
        (
            "enum A { b = class C implements D, E { f() {} }, g }",
            &["A", "b", "C", "f", "g"],
        ),
        (
            "enum A { b = function () { enum C { d, e } type F = G; }, h }",
            &["A", "b", "C", "d", "e", "F", "h"],
        ),
        ("enum A { b interface C, D { } e }", &["A", "b", "D"]),
        ("enum A { type B = C<D, E> f, g }", &["A", "type", "E", "g"]),
        (
            "enum A { type, module, enum }",
            &["A", "type", "module", "enum"],
        ),
        // The enum before it lacks its `}`.
        (
            "module M { enum A {\n enum B { c } }",
            &["A", "enum", "B", "c"],
        ),
    ] {
        assert_no_overlap(src);
        let names: Vec<_> = syms(src).into_iter().map(|s| s.0).collect();
        assert_eq!(names, want, "{src}");
    }
}

/// #476: a word that ends the declaration before is no modifier of the next.
#[test]
fn a_word_of_the_declaration_before_is_no_modifier() {
    for before in [
        "const f = a => b.default",
        "const f = a => b?.default",
        "const f = a => b.declare",
        "const f = a => b.async",
        "const f = a => b.const",
        "const f = () => [a] as const",
        "const f = () => a satisfies B.default",
        "type f = B.default",
        "type f = B.abstract",
        "type f = typeof declare",
        "type f = typeof async",
        "type f = typeof abstract",
        "class f { x = a.default }",
        "declare class f { m(): B.default }",
    ] {
        for decl in [
            "enum G { H }",
            "interface G {}",
            "type G = H;",
            "namespace G {}",
            "class G {}",
            "function G() {}",
            "const G = () => 1;",
            "export const enum G { H }",
            "declare const enum G { H }",
            "declare module \"G\" {}",
            "export default interface G {}",
            "export declare namespace G {}",
            "export abstract class G {}",
        ] {
            let src = format!("{before}\n{decl}");
            assert_no_overlap(&src);
            let s = syms(&src);
            assert!(s.iter().any(|s| s.0 == "f" && s.3 == before), "{src}");
            assert_eq!(find(&s, "G").3, decl, "{src}");
        }
    }
    // A function without a body or a `;` ends before the next declaration.
    for decl in ["enum G { H }", "interface G {}", "function G() {}"] {
        let s = syms(&format!("declare function f(): B.default\n{decl}"));
        assert_eq!(s[0].3, "declare function f(): B.default");
        assert_eq!((s[1].0.as_str(), s[1].3.as_str()), ("G", decl));
    }
    // A modifier may stand on a line of its own if it is a reserved word.
    let s = syms("export\ndefault\ninterface G {}");
    assert_eq!(s[0].3, "export\ndefault\ninterface G {}");
    let s = syms("abstract\nclass G {}");
    assert_eq!((s[0].2.as_str(), s[0].3.as_str()), ("class", "class G {}"));
    let s = syms("const\nenum G {}");
    assert_eq!(s[0].3, "const\nenum G {}");
    let s = syms("a;\nabstract class G {}");
    assert_eq!(s[0].3, "abstract class G {}");
    // `as` at the end of a line of text takes no operand from the next.
    let s = syms("<p>it is known as\nexport interface G {}");
    assert_eq!(s[0].3, "export interface G {}");
    // `const` belongs to an enum only.
    let s = syms("x = [a, const\ninterface G {}");
    assert_eq!(s[0].3, "interface G {}");
}

/// #472: nested template literals do not hide what follows.
#[test]
fn declarations_after_nested_templates_are_found() {
    let src = "type A = `${Uppercase<`b${c}`>}`;\nclass B { d = `${`'`}`; e(): `a${`b`}` { return `${`{`}`; } }\nenum F { G = `${`,`}`, H }\ninterface I {}";
    let names: Vec<_> = syms(src).into_iter().map(|s| s.0).collect();
    assert_eq!(names, ["A", "B", "d", "e", "F", "G", "H", "I"]);
    assert_eq!(syms(src)[0].3, "type A = `${Uppercase<`b${c}`>}`;");
}

proptest! {
    /// Words that can be a modifier, a name or a declaration, in any order.
    #[test]
    fn modifier_soup_needs_no_overlap_filter(
        parts in proptest::collection::vec(proptest::sample::select(&[
            "export ", "default ", "async ", "declare ", "static ", "abstract ", "function ",
            "class ", "const ", "type ", "interface ", "enum ", "namespace ", "module ", "'m' ",
            "typeof ", "extends ", "as ", "A ", "B ", "a => ", "= ", ". ", ".", ": ", "| ",
            "() ", "() {} ", "{ ", "} ", "( ", ") ", "; ", ", ", "< ", "> ", "\n", "\n", "@",
            "`", "${", "function g() {}", "...", "satisfies ", "is ", "new ", "function f()", "function f(): ", "asserts ", "infer ", "unique ", "keyof ", "- ", "=> ", "( ", "? ", "[ ", "] ",
            "$", "$1 ", "var ", "b = ", "&&!", "++", "b class { ", "abstract class ", "function () {} ", "class { ", "implements ", "+ ", "!",
            "get ", "set ", "readonly ", "private ", "override ", "accessor ",
        ][..]), 0..30),
    ) {
        let src = parts.concat();
        assert_nested(&TypeScriptExtractor.extract(&src));
        prop_assert_eq!(drops(&src), 0, "{:?}", src);
    }
}

/// A `/` that divides, in a `${...}`, does not hide what follows.
#[test]
fn divisions_in_templates_hide_nothing() {
    let src = "export function size(w?: number) { return `${w! / 2}px/${w}`; }\nexport class Box { draw() { return 1; } }\nexport function close() { return `\n}\n`; }\nexport function after() {}";
    let names: Vec<_> = syms(src).into_iter().map(|s| s.0).collect();
    assert_eq!(names, ["size", "Box", "draw", "close", "after"]);
    let src = "const s = `${this.of / 2}/${h}`;\nfunction g() {}\nconst t = `a } b`;";
    assert_eq!(syms(src)[0].0, "g");
}

/// #473: a `{` in the type arguments of a class header is not its body.
#[test]
fn type_arguments_of_a_class_header_are_not_its_body() {
    for header in [
        "class A extends React.Component<{ a: X }, {}>",
        "class A extends mix<{ a: string }>(B)",
        "class A extends B<C<{ a: X; b(): void }>, (a: { b: C }) => { d: E }>",
        "class A extends B<{\n  a: X\n}>",
        "class A implements I<{ a: X }>",
        "class A<T extends { a: X } = {}> extends B<{ a: T }> implements I<{ b: T }>, J<{}>",
        "export abstract class A extends B<{ a: X }>",
        "class A extends B$1<{ a: X }>",
    ] {
        let src = format!(
            "{header} {{\n  p: T;\n  m() {{ return 1; }}\n  n(): U {{}}\n}}\nfunction g() {{}}"
        );
        let s = syms(&src);
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["A", "p", "m", "n", "g"], "{src}");
        assert!(
            s[0].3.starts_with(header) && s[0].3.ends_with("n(): U {}\n}"),
            "{src}"
        );
        assert_eq!(drops(&src), 0, "{src}");
    }
    // One that never closes is as before.
    assert_eq!(
        syms("class A extends B<{ a: X } { m() {} }")[0].3,
        "class A extends B<{ a: X }"
    );
}

/// #473: what JavaScript mode has too.
#[test]
fn modifiers_as_names_and_classes_without_a_name() {
    for word in ["get", "set", "static", "async", "readonly", "declare"] {
        let src = format!("class A {{ {word}(k: K): V {{}} static {word}?(): V; {word}<T>(): T {{}} {word}: T; }}");
        let s = syms(&src);
        let got: Vec<_> = s[1..]
            .iter()
            .map(|s| (s.0.as_str(), s.2.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                (word, "method"),
                (word, "method"),
                (word, "method"),
                (word, "field")
            ],
            "{src}"
        );
    }
    for head in [
        "class",
        "class extends B<{ a: X }>",
        "class<T> extends B<T>",
        "class implements I<{ a: X }>",
        "abstract class extends B",
    ] {
        let src = format!("export default {head} {{ p: T = 1; m(): T {{}} }}\nfunction g() {{}}");
        let names: Vec<_> = syms(&src).into_iter().map(|s| s.0).collect();
        assert_eq!(names, ["p", "m", "g"], "{src}");
    }
    assert_eq!(syms("class implements { m() {} }")[0].0, "implements");
    // Its members are read as such by both scans.
    let names: Vec<_> = syms("x = class { enum\n B() {}\n type\n C() {} }")
        .into_iter()
        .map(|s| s.0)
        .collect();
    assert_eq!(names, ["enum", "B", "type", "C"]);
    assert_eq!(
        drops("x = class extends D { enum\n B {}\n interface\n C {} }"),
        0
    );
}

/// #473: `a$1` is three tokens and one name.
#[test]
fn names_with_a_dollar() {
    for name in ["$", "$a", "a$", "a$b", "a$1", "type$1", "$enum"] {
        for (decl, kind) in [
            (
                format!("function {name}<T>(a: {name}): {name} {{}}"),
                "function",
            ),
            (format!("declare function {name}(a: T): void;"), "function"),
            (format!("class {name}<T> {{}}"), "class"),
            (
                format!("const {name}: {name} = (a: T): {name} => a;"),
                "arrow_fn",
            ),
            (
                format!("interface {name}<T> extends {name}<T> {{}}"),
                "interface",
            ),
            (
                format!("export type {name}<T> = {name}<T>[] | {name};"),
                "type",
            ),
            (format!("declare const enum {name} {{}}"), "enum"),
            (format!("namespace {name} {{}}"), "namespace"),
            (format!("declare namespace b.{name} {{}}"), "namespace"),
        ] {
            let src = format!("{decl}\nfunction z() {{}}");
            let s = syms(&src);
            assert_eq!(s.len(), 2, "{src}");
            let want = if decl.contains("b.") {
                format!("b.{name}")
            } else {
                name.to_string()
            };
            assert_eq!(
                (&s[0].0, s[0].2.as_str(), &s[0].3),
                (&want, kind, &decl),
                "{src}"
            );
            assert_eq!(drops(&src), 0, "{src}");
        }
        let src = format!("class A {{ private {name}: {name}<T> = 1; {name}(): {name} {{}} get {name}() {{}} }}\nenum E {{ {name} = 1, b }}");
        let got: Vec<_> = syms(&src).into_iter().map(|s| (s.0, s.2)).collect();
        let want = [
            ("A", "class"),
            (name, "field"),
            (name, "method"),
            (name, "get"),
            ("E", "enum"),
            (name, "enum_member"),
            ("b", "enum_member"),
        ];
        assert_eq!(
            got,
            want.map(|(a, b)| (a.to_string(), b.to_string())),
            "{src}"
        );
    }
    for src in [
        "type$1 A = B;",
        "$interface A {}",
        "enum$ A {}",
        "namespace$ A {}",
        "$module A {}",
    ] {
        assert!(syms(src).is_empty(), "{src}");
    }
    // A type goes on to the end of such a name, and no further.
    let s = syms("type A = B$1\ntype $C = D$\nconst b = 1");
    assert_eq!(
        (s[0].3.as_str(), s[1].3.as_str()),
        ("type A = B$1", "type $C = D$")
    );
    assert_eq!(syms("type A = B |\ntype $C = D")[0].3, "type A = B |");
}

#[test]
fn declarators_after_the_first() {
    let src = "export const a: Map<string, number> = f<A, B>(1), b = (c: T): U => c, d: V = async <T>(e: T) => { e; };\nlet f!: T, g = function (): T {};";
    let s = syms(src);
    let texts: Vec<_> = s.iter().map(|s| s.3.as_str()).collect();
    assert_eq!(
        texts,
        [
            "b = (c: T): U => c",
            "d: V = async <T>(e: T) => { e; };",
            "g = function (): T {};"
        ]
    );
    assert_eq!(drops(src), 0);
}

/// What a field's value holds is found, and the field ends with it (#473).
#[test]
fn declarations_in_the_fields_of_a_class() {
    for value in [
        "(a: T): U => { function i() {} };",
        "function i<T>(): T {}",
        "class i<T> extends B<{ a: T }> {}",
        "f(async function i() {});",
        "{ a: [function i() {}] };",
    ] {
        let src = format!("class A {{ x: T = {value}\n y() {{}} }}\nfunction g() {{}}");
        let s = syms(&src);
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["A", "x", "i", "y", "g"], "{src}");
        assert_eq!(s[1].3, format!("x: T = {value}"), "{src}");
        assert_eq!(drops(&src), 0, "{src}");
    }
    for value in ["a++", "b.c!", "<a/>", "d--"] {
        let s = syms(&format!("class A {{ x = {value}\n y() {{}} }}"));
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["A", "x", "y"], "{value}");
    }
    let s = syms("class A { static { function i() {} } [a]() { const j = () => 1; } }");
    let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["A", "i", "j"]);
}

/// A run of modifiers is read once, also when no member follows it.
#[test]
fn runs_of_modifiers_are_linear() {
    for (unit, end) in [("#", ""), ("declare #", ""), ("static ", "a<"), ("#", "a(")] {
        let src = format!("class A {{ {}{end} }}", unit.repeat(300_000 / unit.len()));
        let t = std::time::Instant::now();
        TypeScriptExtractor.extract(&src);
        let took = t.elapsed().as_secs_f64();
        assert!(took < 5.0, "{unit:?}: {took} s");
    }
    let s = syms("class A { static #* a< b() {} static #a() {} }");
    let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["A", "b", "#a"]);
}

/// The same for functions without a body, whatever their return types.
#[test]
fn runs_of_signatures_are_linear() {
    for unit in [
        "function f()\n",
        "function f(): ",
        "function f(): T |\n",
        "function f<",
        "function f(): (",
        "function f(): (a) => ",
        "function f(): abstract\n",
        "type is ",
        ": module is {",
        "asserts ",
        "T\n<",
        "T\n[",
        "z.infer<",
    ] {
        let src = unit.repeat(300_000 / unit.len());
        let t = std::time::Instant::now();
        TypeScriptExtractor.extract(&src);
        let took = t.elapsed().as_secs_f64();
        assert!(took < 5.0, "{unit:?}: {took} s");
    }
}

/// `implements` is a class's name unless a name follows it.
#[test]
fn a_class_named_implements() {
    for (src, want) in [
        ("class implements { m() {} }", &["implements", "m"][..]),
        ("class implements B { m() {} }", &["m"]),
    ] {
        let s = syms(src);
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, want, "{src}");
    }
}

/// The kinds of accessors, and a modifier alone on its line as a field.
#[test]
fn accessors_and_modifiers_on_their_own_line() {
    let kinds = |src: &str| -> Vec<(String, String)> {
        let x = TypeScriptExtractor.extract(src);
        x.symbols
            .iter()
            .skip(1)
            .map(|s| (s.name.clone(), s.lang_kind.clone().unwrap_or_default()))
            .collect()
    };
    let own = |v: &[(&str, &str)]| -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    assert_eq!(
        kinds("class A { set a(v) {} static get b(): T {} async c() {} set(d) {} get<T>() {} }"),
        own(&[
            ("a", "set"),
            ("b", "get"),
            ("c", "method"),
            ("set", "method"),
            ("get", "method")
        ])
    );
    assert_eq!(
        kinds("class A {\n readonly\n a: T\n declare\n b() {} }"),
        own(&[
            ("readonly", "field"),
            ("a", "field"),
            ("declare", "field"),
            ("b", "method")
        ])
    );
}

/// After a class's name comes its header or its body, not a word.
#[test]
fn class_in_text_is_no_class() {
    let src = "const a = <A>\n a world class reader and\n <b/> more <C d={1}>{this.e}</C>\n</A>;\nclass B extends C { m() {} }";
    let s = syms(src);
    let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["B", "m"]);
}

/// An expression ends at an `interface`, as at a `type` (found by the soup).
#[test]
fn an_interface_ends_an_expression() {
    for src in [
        "const b = a => c interface namespace namespace () {} export",
        "const b = a => as export interface namespace namespace () {} export",
        "class A { x = c interface namespace namespace () {} }",
    ] {
        assert_eq!(drops(src), 0, "{src}");
    }
    let s = syms("const b = a => c interface D {}");
    assert_eq!(s[0].3, "const b = a => c");
    assert_eq!(s[1].0, "D");
}

/// `!` ends a field's value only after an operand.
#[test]
fn a_prefix_operator_ends_no_field() {
    for value in [
        "!",
        "a &&!",
        "a =!",
        "new A(!b) ||!",
        "a ? !",
        "typeof!",
        "a + ++",
        "a as!",
    ] {
        let src = format!("class A {{ x ={value}\n b\n m() {{}} }}");
        let s = syms(&src);
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["A", "x", "m"], "{src}");
        assert_eq!(s[1].3, format!("x ={value}\n b"), "{src}");
    }
}

/// A class without a name after `abstract`, a cast and a decorator, and the
/// word in JSX text.
#[test]
fn what_is_before_a_class_without_a_name() {
    for (src, want) in [
        ("export default abstract class { m() {} }", &["m"][..]),
        (
            "export default abstract class<T> extends B<T> { m() {} }",
            &["m"],
        ),
        ("const a = abstract class { m() {} }", &["m"]),
        ("const a = <any>class { m() {} }", &["m"]),
        ("const a = @b.c class { m() {} }", &["m"]),
        ("const a = <p>The CSS class {b} is used</p>;", &[]),
        ("const a = <p>an abstract class {b}</p>;", &[]),
        ("const a = <p>pick a class<b>{x}</b></p>;", &[]),
        ("const a = <p>The class {a.b(c)}</p>;", &[]),
    ] {
        let s = syms(&format!("{src}\nclass D {{}}"));
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names[..names.len() - 1], *want, "{src}");
        assert_eq!(names[names.len() - 1], "D", "{src}");
    }
}

/// Where a field and an expression end: at no `,` in type arguments, at no
/// member or name that spells a word of the language.
#[test]
fn what_ends_no_expression() {
    let s = syms("class A { x: Map<A,\n B> = new Map<A,\n B>(); m() {} }");
    assert_eq!(s[1].3, "x: Map<A,\n B> = new Map<A,\n B>();");
    assert_eq!((s.len(), s[2].0.as_str()), (3, "m"));
    for value in ["a.interface", "a + interface$1", "a.type", "a + interface"] {
        let s = syms(&format!("const f = () => {value}\nfoo()"));
        assert_eq!(s.len(), 1, "{value}");
        assert_eq!(s[0].3, format!("const f = () => {value}"));
    }
    let src = "const f = a => async function () { b() }";
    assert_eq!(syms(src)[0].3, src);
}

/// Members named by a word and a `$`.
#[test]
fn members_with_a_dollar() {
    let x = TypeScriptExtractor.extract(
        "class A { get$1 = 1; static$ = 2; set$() {} constructor$1() {} constructor() {} }\nclass extends$1 {}\nconst g = async => 1;",
    );
    let got: Vec<_> = x
        .symbols
        .iter()
        .map(|s| (s.name.as_str(), s.lang_kind.as_deref().unwrap_or("")))
        .collect();
    assert_eq!(
        got,
        [
            ("A", "class"),
            ("get$1", "field"),
            ("static$", "field"),
            ("set$", "method"),
            ("constructor$1", "method"),
            ("constructor", "constructor"),
            ("extends$1", "class"),
            ("g", "arrow_fn"),
        ]
    );
}

/// The type and the value of an index signature or a computed member are no
/// fields, but a value can hold declarations.
#[test]
fn types_of_members_without_a_name() {
    for member in [
        "[k: string]: any;",
        "[k: string]: any\n",
        "static readonly [k: string]: B | C;",
        "[P in 'a']: any;",
        "[a]: B;",
        "[a]?: B;",
        "[a](): B;",
        "[a](b: C): { d: E } {}",
        "[a] = b;",
        "[a]: B = null;",
        "[a]: B = c\n",
        "[a]? = new B<C, D>(e);",
        "@b() static [a]: any = null\n",
    ] {
        let src = format!("class A {{ {member} m() {{}} n: T }}\nfunction g() {{}}");
        let s = syms(&src);
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["A", "m", "n", "g"], "{src}");
    }
    let s =
        syms("class A { [a] = () => { function f() {} }; [b]: C = class D { x = 1 }\n m() {} }");
    let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["A", "f", "D", "x", "m"]);
}

/// `abstract` is a member's name in a decorator.
#[test]
fn a_decorator_named_abstract() {
    let s = syms("const a = @b.abstract class { m() {} }\nconst c = @b.d class { n() {} }");
    let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["m", "n"]);
}

/// `type` at the end of a line is a field's name after a modifier, so what
/// follows is no type alias.
#[test]
fn a_field_named_type_after_a_modifier() {
    for modifier in ["static", "readonly", "private static", "declare", "async"] {
        for class in ["class A", "x = class"] {
            let src = format!("{class} {{ {modifier} type\n b = 1\n m() {{}} }}");
            let s = syms(&src);
            let names: Vec<_> = s.iter().map(|s| (s.0.as_str(), s.2.as_str())).collect();
            let want = [("type", "field"), ("b", "field"), ("m", "method")];
            assert_eq!(names[names.len() - 3..], want, "{src}");
            assert_eq!(drops(&src), 0, "{src}");
        }
    }
    // Without a modifier too, and nowhere an alias, a namespace or a module.
    let s = syms("class A { type\n x = 1\n y = type\n z = 2 }");
    let names: Vec<_> = s.iter().map(|s| (s.0.as_str(), s.3.as_str())).collect();
    let want = [
        ("type", "type"),
        ("x", "x = 1"),
        ("y", "y = type"),
        ("z", "z = 2"),
    ];
    assert_eq!(names[1..], want);
    assert!(syms("type\nA = B;\nnamespace\nC {}\nmodule\nD {}").is_empty());
}

/// #481: a function without a body needs no `;` before a line break, a `}` or
/// the end of the file, wherever its return type ends.
#[test]
fn functions_without_a_body_or_semicolon() {
    let types = [
        "",
        ": T",
        ": void",
        ":\n  | A\n  | B",
        ": A |\n  B",
        ": A\n  & B",
        ": { a: T;\n b(): U }",
        ": { a: T }[]",
        ": (a: T) => U",
        ": (a: T)\n  => { b: U }",
        ": new () => T",
        ": abstract new (a: T) => U",
        ": <V>(a: V) => V",
        ": A extends B ? C : D",
        ": A extends (infer U)[]\n  ? U\n  : A extends { b: infer V }\n    ? V\n    : never",
        ": keyof T",
        ": keyof typeof a",
        ": typeof a.b",
        ": typeof a\n  .default",
        ": readonly T[]",
        ": unique symbol",
        ": import('x').Y<T>",
        ": typeof import('x')",
        ": a is T",
        ": type is T",
        ": module is T[]",
        ": this is T",
        ": asserts a is T",
        ": asserts a",
        ": asserts type is T",
        ": type is { a: T }",
        ": asserts module is { a: T }",
        ": module is <V>(a: V) => T",
        ": abstract\n  new () => T",
        ": asserts",
        ": is",
        ": [a: T, b?: U, ...c: V[]]",
        ": `a${T}b`",
        ": 'a' | -1",
        ": Promise<\n  A,\n  B<C>\n>",
        ": z.infer<typeof a>",
        ": T['a'][number]",
        ": type",
        ": async",
        ": abstract",
        ": A.type",
        ": $T",
        ": T$1<U>",
        "\n  : T",
    ];
    for t in types {
        for before in [
            "",
            "declare ",
            "export ",
            "export declare ",
            "export default ",
        ] {
            for args in ["()", "<T,\n U>(a: T,\n b = c)"] {
                let decl = format!("{before}function f{args}{t}");
                for after in [
                    "",
                    "\n",
                    "\ng()",
                    "\n[a].b()",
                    "\n(a)",
                    "\n`c`",
                    "\n@b class G {}",
                    "\nexport { a }",
                    "\nexport function f() {}",
                    "\nfunction f() {}",
                    "\nabstract class G {}",
                    "\ntype G = A",
                    "\nconst a = 1",
                    "\ndeclare const a: T",
                    "\ninterface G {}",
                    "\nenum G {}",
                    "\nnamespace G {}",
                    "\n// a\nx",
                    " // a",
                    " /* a */ /* b\n */ x",
                ] {
                    let src = format!("{decl}{after}");
                    let s = syms(&src);
                    let (name, kind, text) = (s[0].0.as_str(), s[0].2.as_str(), s[0].3.as_str());
                    assert_eq!(
                        (name, kind, text),
                        ("f", "function", decl.as_str()),
                        "{src}"
                    );
                    let more = usize::from(after.contains('G') || after.contains("f()"));
                    assert_eq!(s.len(), 1 + more, "{src}");
                    assert_eq!(drops(&src), 0, "{src}");
                }
                // In a block, and with the `;`.
                let src =
                    format!("declare namespace A {{ {decl} }}\ndeclare global {{\n{decl};\n}}");
                let s = syms(&src);
                assert_eq!(s.len(), 3, "{src}");
                assert_eq!(
                    (s[1].3.as_str(), &s[2].3),
                    (decl.as_str(), &format!("{decl};"))
                );
            }
        }
    }
}

/// Overloads, then the implementation: one symbol each, as with a `;`.
#[test]
fn overloads_without_semicolons() {
    for end in ["", ";"] {
        let src = format!("export function f(a: A): B{end}\nexport function f(a: C): D{end}\nexport function f(a: any): any {{ function g() {{}} }}\nfunction h() {{}}");
        let s = syms(&src);
        let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["f", "f", "f", "g", "h"]);
        assert_eq!(s[1].3, format!("export function f(a: C): D{end}"));
    }
    let s = syms("abstract class A { abstract m(): T\n [a](): U\n abstract n(): a is T\n abstract o(): type\n p(): X\n <V>(): W\n q(a) {} }");
    let names: Vec<_> = s.iter().map(|s| (s.0.as_str(), s.3.as_str())).collect();
    assert_eq!(names[1], ("m", "abstract m(): T"));
    assert_eq!(names[2], ("n", "abstract n(): a is T"));
    assert_eq!(names[3], ("o", "abstract o(): type"));
    assert_eq!(names[4], ("p", "p(): X"));
    assert_eq!(names[5], ("q", "q(a) {}"));
}

/// What is no function without a body, and the return types of those with one.
#[test]
fn functions_with_a_body_or_none_at_all() {
    for src in [
        "function f(a) b",
        "function f(a): T b",
        "x = function f(a)\ng()",
        "x = function f(a): T",
        "(function f(a)\n)",
        "<p>a function f(a)\n b</p>",
        "function f(a",
        "function f",
        "function f(a): T = 1",
    ] {
        assert!(syms(src).is_empty(), "{src}");
    }
    for ret in [
        "type is T",
        "asserts module is T",
        "a is { b: T }",
        "z.infer<(typeof a)[T]>",
        "A.is",
        "a.keyof<T>",
        "T",
        "T\n",
    ] {
        let src = format!("function f(type: any): {ret} {{ function g() {{}} }}");
        let s = syms(&src);
        assert_eq!(s.len(), 2, "{src}");
        assert_eq!(s[0].3, src);
        let src = format!(
            "const f = (type: any): {} => {{ function g() {{}} }}",
            ret.trim()
        );
        assert_eq!(syms(&src).len(), 2, "{src}");
    }
    // Still declarations.
    for src in [
        "type A = B |\ntype is = C",
        "type A = B |\ntype is<U> = C",
        "type A = B |\nmodule is.a {}",
        "type A = B |\nmodule is {}",
    ] {
        assert_eq!((syms(src).len(), drops(src)), (2, 0), "{src}");
        assert_eq!(syms(src)[0].3, "type A = B |", "{src}");
    }
    assert_eq!(syms("a: module M {}\nb: namespace N {}").len(), 2);
    assert_eq!(syms("module is {}\nlet a:\nmodule is {}").len(), 2);
    let s = syms("let a: T\ntype is = B\ntype is<U> = C\nnamespace is {}\nmodule is.a {}");
    let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["is", "is", "is", "is.a"]);
}

/// `a!!` ends a value, and a class can follow `...`.
#[test]
fn double_assertions_and_spread_classes() {
    let s = syms("class A { a = c!!\n m() {}\n b = [...class extends B { n() {} }] }");
    let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["A", "a", "m", "b", "n"]);
}

/// A parameter that is checked can have any name, a word of types included,
/// and so can a type.
#[test]
fn words_of_types_as_names() {
    for word in [
        "is",
        "asserts",
        "unique",
        "keyof",
        "infer",
        "readonly",
        "abstract",
        "as",
        "type",
        "module",
        "namespace",
        "async",
        "declare",
        "this",
        "a",
        "newer",
        "new$",
        "typeof$a",
    ] {
        for ret in [
            format!("{word} is T"),
            format!("{word} is {{ a: T }}"),
            format!("asserts {word} is T"),
            format!("asserts {word} is {{ a: T }}"),
            format!("asserts {word}"),
            format!("typeof {word}"),
            format!("typeof {word}.{word}"),
            format!("A.{word}"),
            format!("A | A.{word}<T>"),
        ] {
            // (That checks a parameter `asserts`, for TypeScript too.)
            if ret.starts_with("asserts is") {
                continue;
            }
            for (src, more) in [
                (
                    format!("function f({word}: any): {ret} {{ function g() {{}} }}"),
                    1,
                ),
                (format!("declare function f({word}: any): {ret};"), 0),
                (format!("declare function f({word}: any): {ret}"), 0),
                (
                    format!("const f = ({word}: any): {ret} => {{ function g() {{}} }}"),
                    1,
                ),
            ] {
                let after = format!("{src}\nfunction h() {{}}");
                let s = syms(&after);
                assert_eq!(
                    (s[0].0.as_str(), s[0].3.as_str()),
                    ("f", src.as_str()),
                    "{after}"
                );
                assert_eq!(s.len(), 2 + more, "{after}");
                assert_eq!(drops(&after), 0, "{after}");
            }
        }
    }
    for ty in [
        "is", "asserts", "unique", "infer", "as", "abstract", "async", "type", "module",
    ] {
        for ty in [
            ty.to_string(),
            format!("{ty}[]"),
            format!("A | {ty}<B>"),
            format!("{ty}.a"),
        ] {
            let src = format!("function f(): {ty} {{ function g() {{}} }}");
            assert_eq!(syms(&src).len(), 2, "{src}");
        }
    }
    // Still operators.
    for ty in [
        "unique symbol",
        "keyof { a: T }",
        "readonly { a: T }[]",
        "keyof\n  T",
        "infer U",
        "typeof is",
        "new () => { a: T }",
        "A extends (infer is)[] ? is : { a: T }",
        "asserts a is keyof { a: T }",
        "asserts is T",
    ] {
        let src = format!("function f(): {ty} {{ function g() {{}} }}");
        assert_eq!(syms(&src).len(), 2, "{src}");
    }
}

/// `typeof a.class`: a member can have the name of any keyword.
#[test]
fn keywords_as_members_in_types() {
    for word in [
        "class",
        "function",
        "enum",
        "interface",
        "new",
        "typeof",
        "import",
        "const",
    ] {
        for ty in [
            format!("typeof a.{word}"),
            format!("a\n .{word}<T>"),
            format!("a.{word}.b[]"),
        ] {
            let src = format!("function f(): {ty} {{}}\ntype A = {ty};\nclass C {{ a: {ty}; b(): {ty} {{}} }}\ndeclare function g(): {ty}\nenum D {{}}");
            let s = syms(&src);
            let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
            assert_eq!(names, ["f", "A", "C", "a", "b", "g", "D"], "{src}");
            assert_eq!(s[1].3, format!("type A = {ty};"));
            assert_eq!(s[5].3, format!("declare function g(): {ty}"));
        }
    }
}

/// `+` and `-` on a new line start the next statement, unless a type is due.
#[test]
fn a_sign_on_a_new_line_ends_a_type() {
    for next in ["++x", "--x", "-x", "+x", "- 1", "+(a)"] {
        for decl in [
            "type f = B",
            "type f = B[]",
            "declare function f(): T",
            "declare function f(): A<B>",
        ] {
            let src = format!("{decl}\n{next}");
            assert_eq!(syms(&src)[0].3, decl, "{src}");
        }
    }
    for decl in [
        "type f = 1 |\n -1",
        "type f =\n -1",
        "type f = -1\n | -2",
        "type f = {\n -readonly [K in T]+?: X\n}",
        "type f = {\n +readonly [K in T]\n -?: X\n}",
        "type f = A extends B ? {\n -readonly [K in T]-?: X\n}\n : never",
    ] {
        assert_eq!(syms(&format!("{decl}\nx"))[0].3, decl);
    }
}

/// An arrow function's return type in parentheses, and function types.
#[test]
fn arrow_functions_that_return_functions() {
    for ret in [
        "(() => T)",
        "((a: T) => U)",
        "((a) => { b: T })",
        "(() => T) | U",
        "(A | B)",
        "(A | B)[]",
        "(A)[]",
        "(new () => T)",
        "(typeof a)",
        "(<V>(a: V) => V)",
        "([A, B])[]",
        "({ a: T })[]",
        "(A.B)",
        "('a')",
        "(keyof T)",
        "(() => T)\n ",
        // Whole function types.
        "() => T",
        "(a: T) => U",
        "(a) => U",
        "(a, b) => U",
        "(a?) => U",
        "(...a) => U",
        "({ a }) => U",
        "([a]: B) => U",
        "($a: T) => U",
        "(a$1) => (() => T)",
        "(this: T) => U",
        "(public B) => U",
        "(private) => U",
        "new (a: T) => U",
        "<V>(a: V) => V",
        "Promise<(() => T)>",
    ] {
        for body in ["{ function g() {} }", "(b) => { function g() {} }"] {
            let src =
                format!("const f = (a: A): {ret} => {body};\nclass C {{ x = (): {ret} => 1; }}");
            let s = syms(&src);
            let names: Vec<_> = s.iter().map(|s| s.0.as_str()).collect();
            assert_eq!(names, ["f", "g", "C", "x"], "{src}");
            assert_eq!(s[0].3, src[..src.find(";\n").unwrap() + 1], "{src}");
        }
    }
    // Where the type ends shows in a function with a body and in an alias.
    for ty in [
        "({ a }) => U",
        "([a]) => U",
        "([a]: B) => U",
        "({ a }, b) => U",
        "({ a }: B) => U",
        "(public a) => U",
        "(private a, b) => U",
        "(protected a: T) => U",
        "(public) => U",
        "(public: T) => U",
        "(a = 1) => U",
        "(a?: T) => U",
        "() => U",
        "(...a) => U",
    ] {
        let src = format!("function f(): {ty} {{ function g() {{}} }}\ntype A = {ty}\nlet x;");
        let s = syms(&src);
        assert_eq!(
            (s[0].0.as_str(), s[1].0.as_str(), s.len()),
            ("f", "g", 3),
            "{src}"
        );
        assert_eq!(s[2].3, format!("type A = {ty}"));
    }
    let s =
        syms("type A = (B) => C;\ntype D = (B)\nlet a: (() => T) = b;\nfunction f(): (() => T) {}");
    assert_eq!(
        (s[0].3.as_str(), s[1].3.as_str(), s.len()),
        ("type A = (B) => C;", "type D = (B)", 3)
    );
}

/// `as is B<A>` (fp-ts), and the same for every word that can be read as part
/// of a type, in every declaration with a return type.
#[test]
fn predicates_on_words_of_types() {
    for word in [
        "as", "infer", "readonly", "keyof", "unique", "asserts", "in", "is", "abstract",
    ] {
        for ret in [
            format!("{word} is T"),
            format!("{word} is B<A>"),
            format!("{word} is z.B<A> & {{ a: T }}"),
            format!("{word} is T[]"),
            format!("asserts {word} is B<A>"),
            format!("asserts {word}"),
        ] {
            if ret.starts_with("asserts is") {
                continue;
            }
            let names = |src: &str| -> Vec<String> { syms(src).into_iter().map(|s| s.0).collect() };
            let arrow = format!("export const f = <A>({word}: B<A>): {ret} => {word}.length > 0;");
            let s = syms(&format!("{arrow}\nfunction k() {{}}"));
            assert_eq!((s[0].3.as_str(), s.len()), (arrow.as_str(), 2), "{arrow}");
            let block = format!(
                "const f = ({word}: any): {ret} => {{ function g() {{}} }};\nfunction k() {{}}"
            );
            assert_eq!(names(&block), ["f", "g", "k"], "{block}");
            let body =
                format!("function f({word}: any): {ret} {{ function g() {{}} }} function k() {{}}");
            assert_eq!(names(&body), ["f", "g", "k"], "{body}");
            let method = format!("f({word}: any): {ret} {{ function g() {{}} }}");
            let class = format!("class C {{ {method} k() {{}} }}");
            assert_eq!(names(&class), ["C", "f", "g", "k"], "{class}");
            assert_eq!(syms(&class)[1].3, method);
            for end in ["", ";"] {
                let declare = format!("declare function f({word}: any): {ret}{end}");
                let s = syms(&format!("{declare}\nfunction k() {{}}"));
                assert_eq!(
                    (s[0].3.as_str(), s.len()),
                    (declare.as_str(), 2),
                    "{declare}"
                );
            }
        }
    }
}

/// A `[` or `<` on a new line goes on with a type that needs an operand.
#[test]
fn an_operand_on_a_new_line() {
    for decl in [
        "type f =\n  [A, B]",
        "type f =\n  <T>(a: T) => T",
        "type f = A |\n  [B]",
        "type f = A &\n  <T>(a: T) => T",
        "type f = keyof\n  [A]",
        "type f<S> = S extends `${string}`\n  ? [A]\n  :\n  [B]",
        "type f = () =>\n  <T>(a: T) => T",
    ] {
        let s = syms(&format!("{decl}\nfunction g() {{}}"));
        assert_eq!((s[0].3.as_str(), s.len()), (decl, 2));
    }
    let s = syms("function f():\n  [A] { function g() {} }");
    assert_eq!(s.len(), 2);
}

/// A signature without a `;` can follow another statement on its line.
#[test]
fn a_signature_after_a_statement_on_its_line() {
    for before in [
        "const w = 1; ",
        "{ } ",
        "function v() { } ",
        "namespace N { ",
    ] {
        for decl in ["declare function u9(): A", "function u9(a)"] {
            let src = format!("{before}{decl}");
            assert_eq!(syms(&src).last().unwrap().3, decl, "{src}");
        }
    }
}

/// An operator before a type does not go on with the type before it.
#[test]
fn a_type_ends_before_a_prefix_operator() {
    for word in [
        "typeof", "keyof", "infer", "unique", "readonly", "new", "asserts", "abstract",
    ] {
        let src = format!("declare function f(): {{ }} {word} () {{}} ");
        assert_eq!(drops(&src), 0, "{src}");
        let src = format!("interface function f(): {{ }} {word} () {{}} ");
        assert_eq!(drops(&src), 0, "{src}");
        let src = format!("type A = B {word} C");
        assert_eq!(syms(&src)[0].3, "type A = B", "{src}");
    }
}

/// Keywords without their name before a function whose return type has braces.
#[test]
fn keywords_before_a_function() {
    for kw in [
        "interface",
        "enum",
        "namespace",
        "module",
        "type",
        "class",
        "abstract class",
    ] {
        for ret in ["{ }", "{ } | T", "A<{ }>", "typeof a.b", "T"] {
            for tail in [
                "extends", "is", "as", "in", "typeof", "keyof", "|", "", "\n",
            ] {
                for body in ["() {} ", "{} ", "{ a: T } {} ", "T {} "] {
                    let src = format!("{kw} function f(): {ret} {tail} {body}");
                    assert_eq!(drops(&src), 0, "{src}");
                }
            }
        }
    }
    assert_eq!(
        syms("interface function f(): { } { function g() {} }")[0].0,
        "f"
    );
}

/// `static` is a modifier on a line of its own too; no other word is.
#[test]
fn static_on_a_line_of_its_own() {
    for member in [
        "get y() {}",
        "y() {}",
        "y = 1;",
        "*y() {}",
        "readonly y: T;",
    ] {
        let s = syms(&format!("class A {{\n static\n {member}\n}}"));
        assert_eq!((s.len(), s[1].0.as_str()), (2, "y"), "{member}");
        assert_eq!(s[1].3, format!("static\n {member}"));
        for word in [
            "readonly", "public", "declare", "override", "abstract", "async",
        ] {
            let s = syms(&format!("class A {{\n {word}\n {member}\n}}"));
            assert_eq!(
                (s[1].0.as_str(), s[2].0.as_str()),
                (word, "y"),
                "{word} {member}"
            );
        }
    }
    assert_eq!(syms("class A { static\n}")[1].0, "static");
    assert_eq!(
        syms("class A {\n static\n { function f() {} }\n}")[1].0,
        "f"
    );
}
