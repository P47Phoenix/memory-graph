use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.ml");

fn run(src: &str) -> Extraction {
    let out = OcamlExtractor.extract(src);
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

#[test]
fn fixture() {
    let s = syms(SHAPES);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("max_sides", Variable, "let"),
            ("pi", Variable, "let"),
            ("name'", Variable, "let"),
            ("quote", Variable, "let"),
            ("raw", Variable, "let"),
            ("area", Function, "let"),
            ("even", Function, "let"),
            ("odd", Function, "let"),
            ("square", Function, "let"),
            ("classify", Function, "let"),
            ("+.", Function, "let"),
            ("let*", Function, "let"),
            ("mod", Function, "let"),
            ("width", Variable, "let"),
            ("height", Variable, "let"),
            ("tagged", Function, "let"),
            ("local", Variable, "let"),
            ("color", Type, "type"),
            ("Red", Constant, "constructor"),
            ("Green", Constant, "constructor"),
            ("Blue", Constant, "constructor"),
            ("depth", Variable, "field"),
            ("dark", Variable, "field"),
            ("tree", Type, "type"),
            ("Leaf", Constant, "constructor"),
            ("Node", Constant, "constructor"),
            ("point", Type, "type"),
            ("x", Variable, "field"),
            ("y", Variable, "field"),
            ("o", Variable, "field"),
            ("expr", Type, "type"),
            ("Int", Constant, "constructor"),
            ("Pair", Constant, "constructor"),
            ("alias", Type, "type"),
            ("tag", Type, "type"),
            ("open_", Type, "type"),
            ("open_", Type, "type_extension"),
            ("Extra", Constant, "constructor"),
            ("never", Type, "type"),
            ("Bad_shape", Type, "exception"),
            ("Again", Type, "exception"),
            ("length", Function, "external"),
            ("SHAPE", Module, "module_type"),
            ("t", Type, "type"),
            ("area", Function, "val"),
            ("sides", Variable, "val"),
            ("Sub", Module, "module"),
            ("z", Variable, "val"),
            ("Circle", Module, "module"),
            ("t", Type, "type"),
            ("area", Function, "let"),
            ("sides", Variable, "let"),
            ("Sub", Module, "module"),
            ("z", Variable, "let"),
            ("Make", Module, "functor"),
            ("twice", Function, "let"),
            ("Even", Module, "module"),
            ("t", Type, "type"),
            ("t", Type, "type"),
            ("Odd", Module, "module"),
            ("Colors", Module, "module"),
            ("t", Type, "type"),
            ("compare", Variable, "let"),
            ("counter", Type, "class"),
            ("count", Variable, "val"),
            ("reset", Method, "method"),
            ("incr", Method, "method"),
            ("get", Method, "method"),
            ("other", Type, "class"),
            ("m", Method, "method"),
            ("readable", Type, "class_type"),
            ("read", Method, "method"),
            ("prints it", Function, "test"),
            ("versioned", Variable, "let"),
            ("last", Variable, "let"),
        ]
    );
    assert_eq!(find(&s, "name'").3, "let name' = \"a\\\"(*\"");
    assert_eq!(find(&s, "quote").3, "and quote = '\"'");
    assert_eq!(find(&s, "raw").3, "let raw = {id|let x = 1 |} (* |id}");
    assert!(find(&s, "color").3.ends_with("[@@deriving show, eq]"));
    assert_eq!(find(&s, "Green").3, "Green of int * string");
    assert_eq!(
        find(&s, "Blue").3,
        "Blue of { depth : int; mutable dark : bool }"
    );
    assert_eq!(find(&s, "dark").3, "mutable dark : bool");
    assert_eq!(find(&s, "Node").3, "Node of 'a tree * 'a * 'a tree");
    assert_eq!(find(&s, "o").3, "o : < m : int; n : int >");
    assert_eq!(find(&s, "y").3, "mutable y : 'v -> int [@default 1]");
    assert_eq!(find(&s, "height").3, "height");
    assert!(find(&s, "local").3.ends_with("end in M.hidden"));
    assert!(find(&s, "Circle")
        .3
        .starts_with("module Circle : SHAPE with"));
    assert!(find(&s, "Circle").3.ends_with("z = () end\nend"));
    assert!(find(&s, "odd").3.starts_with("and odd n") && find(&s, "odd").3.ends_with("even m"));
    assert_eq!(find(&s, "Odd").3, "and Odd : module type of Even = Even");
    assert_eq!(find(&s, "versioned").3, "let versioned = 1");
    assert_eq!(find(&s, "never").3, "type never = |");
}

#[test]
fn lexical_forms() {
    let lit = |s: &str| of_class(s, TokenClass::Literal);
    assert_eq!(
        lit(
            r#"'a' '\'' '"' '\\' '\n' '\065' '\x4F' '\o101' 'é' ' ' '(' "a\"b" "x
y""#
        ),
        [
            "'a'",
            "'\\''",
            "'\"'",
            "'\\\\'",
            "'\\n'",
            "'\\065'",
            "'\\x4F'",
            "'\\o101'",
            "'é'",
            "' '",
            "'('",
            "\"a\\\"b\"",
            "\"x\ny\""
        ]
    );
    assert_eq!(
        texts("'a t x' f'a' ('a, 'b') '\\ '' '\\06' 'ab'"),
        [
            "'", "a", "t", "x'", "f'a'", "(", "'", "a", ",", "'b'", ")", "'\\ '", "' '", "\\",
            "06", "' '", "ab'"
        ]
    );
    assert_eq!(
        lit("1. 1.5e-3 1e+3 1.e3 0xFFl 0x1.8p-3 0xE-1 1_000.5 10L a.(0) x1 1.;2."),
        [
            "1.", "1.5e-3", "1e+3", "1.e3", "0xFFl", "0x1.8p-3", "0xE", "1", "1_000.5", "10L", "0",
            "1.", "2."
        ]
    );
    assert_eq!(
        lit("{|a \"|} {x|b|}|y}|x} {%sql|c|} {%%a.b id|d|} |id} {é|e|é}"),
        [
            "{|a \"|}",
            "{x|b|}|y}|x}",
            "{%sql|c|}",
            "{%%a.b id|d|} |id}",
            "{é|e|é}"
        ]
    );
    assert_eq!(
        texts("{ |a} {a |b} {A|b} {% a|b} {%a}"),
        [
            "{", "|", "a", "}", "{", "a", "|", "b", "}", "{", "A", "|", "b", "}", "{", "%", "a",
            "|", "b", "}", "{", "%", "a", "}"
        ]
    );
    let comment = |s: &str| of_class(s, TokenClass::Comment);
    for c in [
        "(* a (* b *) c *)",
        "(* \"*)\" *)",
        "(* '\"' *)",
        "(* '\\\"' *)",
        "(* {|*)\"|} *)",
        "(* {a|*)|}|a} *)",
        "(* {é|*)|é} *)",
        "(* {Été|*)",
        "(* {%x É|*)",
        "(*)*)",
        "(**)",
        "(***)",
        "(* don't x' \"q\" *)",
        "(* \"(*\" *)",
        "(* x'\"' *)\" *)",
        "(* 'a *)",
        "(* { | *)",
    ] {
        assert_eq!(comment(&format!("a {c} b")), [c], "{c}");
    }
    assert_eq!(
        texts("( * ) ( *) a;;b ; ; `A ``"),
        ["(", "*", ")", "(", "*", ")", "a", ";;", "b", ";", ";", "`", "A", "`", "`"]
    );
    assert_eq!(
        comment("\u{feff}#!/usr/bin/env ocaml\n#!a"),
        ["#!/usr/bin/env ocaml"]
    );
    assert_eq!(texts("a // b /* c"), ["a", "/", "/", "b", "/", "*", "c"]);
}

#[test]
fn reserved_words() {
    let kw = |s: &str| of_class(s, TokenClass::Keyword);
    assert_eq!(
        kw("let x = begin end mod true"),
        ["let", "begin", "end", "mod", "true"]
    );
    assert_eq!(
        kw("[@open] [@@type] [@@@end] [%lazy x] [%%val] let%open x match%lwt.do a;%if b"),
        ["let", "match"]
    );
    assert_eq!(
        kw("[@a.type] \\#let 'type `end x.end lets end' _end end_"),
        Vec::<String>::new()
    );
    assert_eq!(
        kw("l @begin a end x %if o #end"),
        ["begin", "end", "if", "end"]
    );
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "let x = \"a",
        "(* a",
        "(* \" *)",
        "let x = {|a|b}",
        "(* {|a *)",
    ] {
        assert!(errors(&format!("let y = 1\n{src}\nlet z = 1\n")), "{src}");
    }
    for src in [
        "let x = (",
        "let x = )",
        "let x = 'a",
        "type t = {",
        "end",
        "let",
        "in",
        "module M = struct",
        "let x = [",
        "class c = object",
        "let x = begin",
        "let f = let a = 1",
        "if",
        "match x with",
        "and",
        "[%%a",
        "do",
        "(",
    ] {
        assert!(!errors(src), "{src}");
        let s = syms(&format!("let y = 1\n{src} 1\nlet z = 1\n"));
        // An `in` makes the `let` before it an expression.
        assert_eq!(s[0].0, if src == "in" { "z" } else { "y" }, "{src}");
        assert_eq!(s.last().unwrap().0, "z", "{src}");
    }
}

/// Where a structure item starts and where it does not.
#[test]
fn items_and_expressions() {
    assert_eq!(list("let a = 1 let b = 2 let c = f x let d = (1) let e = [] let g = {x} let h = \"\" let i = begin end let j = A let k = true"), "a/let b/let c/let d/let e/let g/let h/let i/let j/let k/let");
    assert_eq!(list("let a = let b = 1 in let c = 2 and d = 3 in b\nlet e = f (let g = 1 in g); let h = 1 in h\nlet i = 1"), "a/let e/let i/let");
    assert_eq!(
        list("let a = if x then let b = 1 in b else let c = 1 in c let d = 1"),
        "a/let d/let"
    );
    assert_eq!(list("let a = fun () -> let b = 1 in b\nand c = x || let d = 1 in d\nlet e = try let f = 1 in f with _ -> let g = 1 in g"), "f:a/let c/let e/let");
    assert_eq!(
        list("let f x = let* a = x in let+ b = a and+ c = d in b let g = 1"),
        "f:f/let g/let"
    );
    assert_eq!(list("let f () = let open M in let exception E of int in let module N = struct let z = 1 end in begin let q = 1 in q end\nlet g = 1"), "f:f/let g/let");
    assert_eq!(list("let f = while true do let a = 1 in a done let g = for i = 1 to 2 do let b = i in b done let h = 1"), "f/let g/let h/let");
    assert_eq!(list("let f = function _ -> . let g = a.b let h = a.(0) let i = a.{0} let j = !a let k = 'a' let l = `A"), "f:f/let g/let h/let i/let j/let k/let l/let");
    // `let ... in` at the top level is an expression.
    assert_eq!(list("let a = 1 in print a\nlet b = 1"), "b/let");
    assert_eq!(list("let a = 1 and b = 2 in a;; let c = 1"), "c/let");
    assert_eq!(list("f ();; g (); let a = 1 in a;; let b = 2;; b"), "b/let");
    assert_eq!(
        list("let open M in let a = 1 in a;; let module N = struct let b = 1 end in b;; let c = 1"),
        "c/let"
    );
    // A last `;` may end an expression.
    assert_eq!(list("let f () = a;\ntype t = int\nlet g () = b (c; let d = 1 in d);\nmodule M = N let h = 1; let i = 1 in i;\nexception E"), "f:f/let t/type f:g/let M/module h/let E/exception");
    // An unfinished item costs only itself.
    assert_eq!(list("let a = let b = 1\nlet c = 2"), "a/let c/let");
    assert_eq!(list("let a = (1, [2\nlet c = 2"), "a/let c/let");
    assert_eq!(
        list("let a = { x = 1\ntype t = int\nmodule M = N"),
        "a/let t/type M/module"
    );
    assert_eq!(
        list("module M = struct let a = (1 end let b = 1"),
        "M/module a/let b/let"
    );
    for (src, last) in [
        ("let g = a;%lwt let b = 1 in b", "let c = 1"),
        ("let g = if[@x] let b = d in b then 1 else 2", "let c = 1"),
        ("let b = x\n  #define y", "let c = 1"),
        ("module M = struct let a = (1)) let b = 2 end", "let c = 1"),
        (
            "module M = struct let a = 1 done let b = 2 end",
            "let c = 1",
        ),
    ] {
        assert_eq!(syms(&format!("{src}\n{last}"))[0].3, src);
    }
    // Extensions and attributes of keywords in expressions.
    assert_eq!(list("let f = begin%lwt let a = 1 in a end let g = a;%lwt let b = 1 in b let h = match%a.b let c = 1 in c with _ -> 1 let i = 1"), "f/let g/let h/let i/let");
    assert_eq!(list("let f = begin[@w \"-8\"] let a = 1 in a end let g = fun[@inline] () -> 1 let h = x[@a] let i = x [@@a] let j = [%e let k = 1 let l = 2]"), "f/let f:g/let h/let i/let j/let");
}

#[test]
fn bindings() {
    assert_eq!(list("let x as y = 1 let f x = 1"), "x/let f:f/let");
    // Nothing in a local module.
    assert_eq!(
        list(
            "let a = let module M = struct module N = struct let hidden = 1 end end in 1 let b = 1"
        ),
        "a/let b/let"
    );
    assert_eq!(
        list("let module M = struct module N = struct let hidden = 1 end end in 1;; let b = 1"),
        "b/let"
    );
    assert_eq!(list("let f x = 1 let g () = 1 let h ~a ?b (c : int) = 1 let i : int -> int = fun x -> x let j : t = function _ -> 1 let k = fun[@inline] x -> x let l (type a) = 1"), "f:f/let f:g/let f:h/let f:i/let f:j/let f:k/let f:l/let");
    assert_eq!(list("let a : t = 1 let (b : int) = 1 let (c) = 1 let d : (module S with type t = int) = (module M) let _e[@a] = 1 let e' = (fun x -> x) 1 let functional = functions"), "a/let b/let c/let d/let _e/let e'/let functional/let");
    assert_eq!(
        list("let a, b = 1, 2 let (c, (d, _)) = x let e, _, f = x"),
        "a/let b/let c/let d/let e/let f/let"
    );
    assert_eq!(syms("let a, b = 1, 2")[0].3, "let a, b = 1, 2");
    assert_eq!(list("let ( * ) a b = 1 let ( .%[] ) a i = 1 let ( .%{;..}<- ) a = 1 let (!) = f let ( :: ) = 1 let ( and+ ) a b = 1 let (or) a b = 1 let ( |> ) x f = f x"), "f:*/let f:.%[]/let f:.%{;..}<-/let !/let ::/let f:and+/let f:or/let f:|>/let");
    for src in [
        "let () = 1",
        "let _ = 1",
        "let _, _ = 1",
        "let { a; b } = 1",
        "let A x = 1",
        "let M.{ a } = 1",
        "let [a; b] = 1",
        "let [| a |] = 1",
        "let 1 = 1",
        "let 'a' = 1",
        "let \"a\" = 1",
        "let (a : int), b = 1",
        "let (A a) = 1",
        "let lazy a = 1",
        "let `A a = 1",
        "let",
        "let rec",
        "let = 1",
        "let%test _ = true",
        "let%test () = true",
        "let%test 'a' = 1",
        "let%test \" \" = 1",
        "let (a, b",
        "let ( \"a\" ) = 1",
        "let ((a, b) as c) = 1",
    ] {
        assert_eq!(list(src), "", "{src}");
    }
    assert_eq!(list("let%lwt a = 1 let%client f x = 1 let%test_unit \"a  b\" = () let%bench {|c|} = 1 let[@a] [@b] rec g x = 1 let%a.b[@c] h = 1"), "a/let f:f/let f:a b/test f:c/test f:g/let h/let");
    let long = syms(&format!("let%test \"{}\" = 1", "é ".repeat(5000)));
    assert_eq!(long[0].0.chars().count(), 255);
}

#[test]
fn types() {
    assert_eq!(list("type t type u = int type 'a v = 'a list type ('a, 'b) w = 'a type +'a x type !-'a y type _ z type nonrec q = q type (_, _) r"), "t/type u/type v/type w/type x/type y/type z/type q/type r/type");
    assert_eq!(list("type t = A type u = A.t type v = A.B.t = B | C type w = private D of int | E type x = M(X).t type y = | F | G type z = private { a : int }"), "t/type A/constructor u/type v/type B/constructor C/constructor w/type D/constructor E/constructor x/type y/type F/constructor G/constructor z/type a/field");
    assert_eq!(list("type t = { a : int; mutable b : int -> c; d : <x : int -> v; y : z>; e[@k] : int; f : 'a. 'a } type u = M.t = { g : int; }"), "t/type a/field b/field d/field e/field f/field u/type g/field");
    assert_eq!(list("type _ t = A : int -> int t | B : { a : int; b : u } -> u t | C [@x \"|D\"] | D of (int, [`X | `Y]) E.t"), "t/type A/constructor B/constructor a/field b/field C/constructor D/constructor");
    assert_eq!(list("type t = .. type t += A | B of int type M.u += private C = M.D | E type u += F = G | H type 'a v = 'a constraint 'a = [> `A ] let x = 1"), "t/type t/type_extension A/constructor B/constructor u/type_extension C/constructor E/constructor u/type_extension F/constructor H/constructor v/type x/let");
    assert_eq!(list("type t := int type u = < m : int > type v = | let a = 1 type w = .. let b = 1 type x = < a : int; b : c > val y : < z : int > val z : int"), "t/type u/type v/type a/let w/type b/let x/type y/val z/val");
    assert_eq!(list("type a = A of b and b = B of a [@@deriving show] and c = { d : a } [@@x | Y] type%ext e = F type[@z] f = G"), "a/type A/constructor b/type B/constructor c/type d/field e/type F/constructor f/type G/constructor");
    assert_eq!(syms("type t = A of int [@@x]")[1].3, "A of int");
    assert_eq!(syms("type t = A | B constraint 'a = int")[2].3, "B");
    assert_eq!(
        list("type _ s = | (::) : int -> int s | Open : int s | Closed : int s"),
        "s/type ::/constructor Open/constructor Closed/constructor"
    );
    assert_eq!(list("type 'a l = 'a list = [] | ( :: ) of 'a * 'a l type b = false | true type u = () type w = | B | () | []"), "l/type []/constructor ::/constructor b/type false/constructor true/constructor u/type ()/constructor w/type B/constructor ()/constructor []/constructor");
    assert_eq!(
        list("type a = [ `A | `B ] type b = (int) type c = (int * int) type d = [ | `A ]"),
        "a/type b/type c/type d/type"
    );
    assert_eq!(list("type t = {\n##V<5## a : int;\n##V>=5## b : int;\n c : < m : a; n : b >; d : int }\nval f :\n##V<5## int -> int"), "t/type c/field d/field f:f/val");
    assert_eq!(
        list("type t = {\n##V<5## a : int;\n b : int; c : < m : a; n : b >; d : int }"),
        "t/type b/field c/field d/field"
    );
    // An attribute after the `;` belongs to the field before it.
    let s =
        syms("type t = { a : int; [@default 0] b : string; [@x] [@y] mutable c : u; d : v; [@z] }");
    let spans: Vec<&str> = s[1..].iter().map(|s| s.3.as_str()).collect();
    assert_eq!(
        spans,
        [
            "a : int; [@default 0]",
            "b : string; [@x] [@y]",
            "mutable c : u",
            "d : v; [@z]"
        ]
    );
    assert_eq!(
        syms("type t = { [@x] a : int [@y]; b : u }")[1].3,
        "a : int [@y]"
    );
    for src in [
        "type",
        "type = int",
        "type 'a",
        "type (",
        "type ;;t",
        "type T = int",
        "type [@@@x] t",
    ] {
        assert!(!list(src).contains("t/type"), "{src}");
    }
    assert_eq!(list("exception A exception B of int * string exception C of { d : int } exception E = F.G exception%x H [@@i] exception a"), "A/exception B/exception C/exception d/field E/exception H/exception");
}

#[test]
fn modules() {
    assert_eq!(list("module A = B module C = struct let a = 1 end module D : sig val a : int end = struct let a = 1 end module E = (struct let b = 1 end : S)"), "A/module C/module a/let D/module a/val a/let E/module b/let");
    assert_eq!(list("module F (X : S) = struct end module G () = X module H = functor (X : S) -> X module I : functor (X : S) -> T module J[@a] (X : S) = X"), "F/functor G/functor H/functor I/functor J/functor");
    assert_eq!(list("module type S = sig type t = int val f : t -> t end module type T module type U = S with type t = int and type u = int with module M = N and module O := P let x = 1"), "S/module_type t/type f:f/val T/module_type U/module_type x/let");
    assert_eq!(list("module A : S with type t = int and type u = int = B module rec C : S with type t = < a : int > = D and E : T = F type t = int module G = H with type t = < m : int > type u"), "A/module C/module E/module t/type G/module u/type");
    assert_eq!(list("module M : module type of N = N module type O = module type of struct include P end let a = 1 module _ = struct let b = 1 end module%test Q = struct let%test _ = 1 end"), "M/module O/module_type a/let b/let Q/module");
    assert_eq!(list("include struct let a = 1 end include (F(X) : S with type t = int) include module type of M open struct let b = 1 end open! N include sig val c : int end type d"), "a/let b/let c/val d/type");
    assert_eq!(
        list(
            "let m = (module struct let a = 1 end : S) let n = 1 module M = (val m : S) let o = 1"
        ),
        "m/let n/let M/module o/let"
    );
    // Items of the payload of a structure-level extension.
    assert_eq!(list("[%%client let a = 1 type t] [%%e {|let b = 1|}] let c = 1 [@@@w let d = 1] let e = [%x let f = 1]"), "a/let t/type c/let e/let");
    assert_eq!(list("include (A : sig [%%re: type t = A] [%%a.b: val x : int] [%%c x: d] end) let e = [%a: type u]"), "t/type A/constructor x/val e/let");
    assert_eq!(
        list("let a = struct let b = 1 end let c = 1"),
        "a/let c/let"
    );
    let s = syms("module M = struct\n let a = 1 [@@x]\n [@@@y] (* c *)\nend [@@z]\n;;");
    assert_eq!(
        (s[0].3.as_str(), s[1].3.as_str()),
        (
            "module M = struct\n let a = 1 [@@x]\n [@@@y] (* c *)\nend [@@z]",
            "let a = 1 [@@x]"
        )
    );
}

#[test]
fn classes() {
    assert_eq!(list("class a = object method b = 1 method c x = let y = 1 in y val d = 1 val mutable virtual e : int end class ['a, 'b] f x = object end class g = h let i = 1"), "a/class m:b/method m:c/method d/val e/val f/class g/class i/let");
    assert_eq!(list("class a : b -> object method c : int end = fun x -> object (self) method! c = 1 method virtual private d : int method%x e = 1 constraint 'a = int inherit z as super method f = object method hidden = 1 end end"), "a/class m:c/method m:c/method m:d/method m:e/method m:f/method");
    assert_eq!(list("class a = let x = object method hidden = 1 end in object method b = x end and c = object method d = 1 end class type virtual e = object val f : int method g : int end"), "a/class m:b/method c/class m:d/method e/class_type f/val m:g/method");
    // An unfinished method costs only itself.
    assert_eq!(
        list("class a = object method b = let c = 1 method d = 2 end"),
        "a/class m:b/method m:d/method"
    );
    // Objects outside classes have no symbols.
    assert_eq!(list("let a = object method b = 1 val c = 2 end let d = object%js method e = 1 end let f = 1"), "a/let d/let f/let");
    assert_eq!(
        syms("class a = object method b = 1; 2 initializer () end")[1].3,
        "method b = 1; 2"
    );
}

#[test]
fn interfaces() {
    assert_eq!(list("val i : < m : int -> int > val j : < m : a -> b; n : c > -> d val k : (a -> b) t val l : < m : < n : a -> b > > val m : < m : a -> b -> c >"), "i/val f:j/val k/val l/val m/val");
    assert_eq!(
        list("open A\nval a : int\nval f : int -> int [@@x]\nval ( + ) : int -> int\nval g : (int -> int) list\nval h : a:(int) -> ?b:int -> unit\nval i : < m : int -> int >\nval%x j : int\nexternal k : int -> int = \"k\" \"l\"\nexception E\ntype t\nval l : t\nmodule M : sig val m : int end\nmodule N := O\nclass c : int -> object method n : int end\nmodule type S\ninclude S with type t := t\nval z : int"),
        "a/val f:f/val f:+/val g/val f:h/val i/val j/val f:k/external E/exception t/type l/val M/module m/val N/module c/class m:n/method S/module_type z/val"
    );
    for src in [
        "val",
        "val A : int",
        "val _ : int",
        "external",
        "module",
        "module type",
        "module a.b",
        "class",
        "class A.b",
        "exception",
    ] {
        assert!(list(src).len() < 12, "{src}: {}", list(src));
    }
}

/// cppo directives are no code: both branches are read.
#[test]
fn directives() {
    assert_eq!(list("#if OCAML >= (4, 8, 0)\nlet a = 1\n#else\nlet a = 2\n#endif\nlet b =\n#ifdef X\n  1\n#else\n  2\n#endif\nlet c = 1\n#define F(x) \\\n  let x = \nlet d = 1\n#undef F\n #include \"x\"\nlet e = 1"), "a/let a/let b/let c/let d/let e/let");
    assert_eq!(
        list("#use \"a\"\nlet a = 1\n#1 \"b.ml\"\nlet b = x\n  #define y\nlet c = 1 #if x"),
        "a/let b/let c/let"
    );
    assert_eq!(list("#if"), "");
    // A line directive does not end an expression.
    let s = syms("let l8 x =\n# 3 \"a.mly\"\n  let junk = 1 in junk\nlet l9 = 1");
    assert_eq!(names(&s), ["l8", "l9"]);
    assert_eq!(s[0].3, "let l8 x =\n# 3 \"a.mly\"\n  let junk = 1 in junk");
    assert_eq!(
        list("let a =\n#12\n  let b = 1 in b\nlet c =\r\n# 1 \"x\" let y\r\n  let d = 1 in d"),
        "a/let c/let"
    );
    assert_eq!(
        syms("let a =\n#12\n  let b = 1 in b")[0].3,
        "let a =\n#12\n  let b = 1 in b"
    );
    // Neither is one: not at the start of a line, no line number.
    assert_eq!(
        syms("let a = x\n  # 3 \"b\"")[0].3,
        "let a = x\n  # 3 \"b\""
    );
    assert_eq!(syms("let a =\n#1.0")[0].3, "let a =\n#1.0");
    assert_eq!(syms("let a = x\n#1 y")[0].3, "let a = x\n#1 y");
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}let é = \"né\"\r\ntype 'a tré = {\r\n  ñ : int;\u{a0}\r\n}\r\n(* 名 *) let x' = 'é'\u{2028}let y\u{a0}= 1\r\n";
    let s = syms(src);
    assert_eq!(names(&s), ["é", "tré", "ñ", "x'", "y"]);
    assert_eq!(
        find(&s, "tré").3,
        "type 'a tré = {\r\n  ñ : int;\u{a0}\r\n}"
    );
    assert_eq!(find(&s, "x'").3, "let x' = 'é'");
}

/// Symbols nest at most `MAX_DEPTH` modules deep, whatever the modules are
/// made of; what follows the nest is found, and what is in it is not lost at
/// the cap.
#[test]
fn symbols_nest_to_a_limit() {
    let cap = items::MAX_DEPTH;
    for (open, close) in [
        ("module M = struct ", "end "),
        ("module type M = sig ", "end "),
        ("module M : sig ", "end "),
        ("module F (X : S) = struct ", "end "),
        ("module M = struct include struct ", "end end "),
        ("module M = F(struct ", "end) "),
        (
            "module rec A : sig end = struct end and M = struct ",
            "end ",
        ),
        ("[%%a module M = struct ", "end] "),
    ] {
        let nest = |n: usize| {
            list(&format!(
                "{}type t = A {}let z = 1",
                open.repeat(n),
                close.repeat(n)
            ))
        };
        let depth =
            |n: usize| nest(n).matches("/module").count() + nest(n).matches("/functor").count();
        let each = depth(1);
        assert_eq!(depth(cap), each * cap, "{open}");
        assert_eq!(depth(cap + 1), each * cap, "{open}");
        assert_eq!(depth(3 * cap), each * cap, "{open}");
        assert!(
            nest(cap - 1).ends_with("t/type A/constructor z/let"),
            "{open}"
        );
        assert!(
            nest(cap).ends_with(" z/let") && !nest(cap).contains("t/type"),
            "{open}"
        );
    }
    // Documented: nested in 63 modules it is reported, in 64 not.
    assert_eq!(cap, 64);
    let inner = |n: usize| {
        list(&format!(
            "{}let a = 1 {}",
            "module M = struct ".repeat(n),
            "end ".repeat(n)
        ))
        .contains("a/let")
    };
    assert!(inner(63) && !inner(64));
    // A class, too, is one of the levels.
    let class = |n: usize| {
        list(&format!(
            "{}class c = object method m = 1 end {} let z = 1",
            "module M = struct ".repeat(n),
            "end ".repeat(n)
        ))
    };
    assert!(class(cap - 2).ends_with("c/class m:m/method z/let"));
    assert!(class(cap - 1).ends_with("c/class z/let"));
    assert!(class(cap).ends_with("M/module z/let"));
}

#[test]
fn raw_identifiers() {
    assert_eq!(list("let \\#type = 1 let \\#let x = x type \\#record = { \\#field : int; mutable \\#val : t } let \\#a, \\#b = c val \\#end : a -> b"), "type/let f:let/let record/type field/field val/field a/let b/let f:end/val");
    assert_eq!(
        texts("\\#type \\# a \\#1"),
        ["\\#type", "\\", "#", "a", "\\", "#", "1"]
    );
}

/// Brackets and blocks nested ever deeper: no recursion.
#[test]
fn deep_nesting_is_bounded() {
    for (open, close) in [
        ("(", ")"),
        ("[", "]"),
        ("begin ", " end"),
        ("module M = struct ", " end "),
        ("let x = ", " in x"),
        ("(* ", " *)"),
        ("[%a ", "]"),
        ("object method m = ", " end"),
        ("{", "}"),
        ("do ", " done"),
        ("module M(X : sig ", " end) = A "),
    ] {
        let src = format!(
            "let f = 1 {}1{} let g = 1",
            open.repeat(100_000),
            close.repeat(100_000)
        );
        let h = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || {
                OcamlExtractor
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
    ("", "let a = 1\n", ""),
    ("", "let ", ""),
    ("", "let a = ", ""),
    ("", "let a = 1 in ", ""),
    ("", "let a = 1 and ", ""),
    ("", "let a = let ", ""),
    ("let ", "a, ", "= 1"),
    ("", "let a, ", ""),
    ("let ", "(", ""),
    ("", "let ( ", ""),
    ("", "let (a : ", ""),
    ("", "let a : ", ""),
    ("let a : ", "b ", ""),
    ("", "let[@a] ", ""),
    ("let", "[@a]", " x = 1"),
    ("let", "%a.b", " x = 1"),
    ("let%a", ".b", " x = 1"),
    ("", "and ", ""),
    ("let a = 1 ", "and b = 1 ", ""),
    ("", "in ", ""),
    ("", "type t = ", ""),
    ("", "type t = A ", ""),
    ("type t = ", "A | ", ""),
    ("type t = ", "| ", ""),
    ("type t = ", "A = ", ""),
    ("type t = ", "= A ", ""),
    ("type t = ", "A of { ", ""),
    ("type t = ", "A of { a : b } ", ""),
    ("type t = { ", "a : b; ", "}"),
    ("type t = { ", "a : < ", "}"),
    ("type t = { ", "a [@b] ", "}"),
    ("type t = { ", "mutable ", "}"),
    ("type ", "'a ", "t"),
    ("type ", "+", "t"),
    ("type ", "_ ", "t"),
    ("type ", "a.", "t"),
    ("", "type t += ", ""),
    ("", "exception E of { ", ""),
    ("", "exception E ", ""),
    ("", "val a : ", ""),
    ("val a : ", "(b) ", ""),
    ("", "external ", ""),
    ("", "module M = struct ", ""),
    ("", "module M = struct ", " end"),
    ("", "module M = struct end ", ""),
    ("", "module type S = sig ", ""),
    ("", "module type of ", ""),
    ("module M = ", "(", ""),
    ("module M ", "(X : sig end) ", "= A"),
    ("", "include ", ""),
    ("", "class c = object ", ""),
    ("class c = object ", "method m = 1 ", "end"),
    ("class c = object ", "method m = let ", "end"),
    ("", "class type ", ""),
    ("", "object ", ""),
    ("", "end ", ""),
    ("", "begin ", ""),
    ("", "do ", ""),
    ("", "done ", ""),
    ("", "begin let ", ""),
    ("", "(let ", ""),
    ("", "(", ""),
    ("", ")", ""),
    ("", "(", ")"),
    ("", "[(", ""),
    ("", "{(}", ""),
    ("", "[", ""),
    ("", "[@", ""),
    ("", "[@a", ""),
    ("", "[@a] ", ""),
    ("", "[@@", ""),
    ("", "[%", ""),
    ("", "[%%a ", ""),
    ("", "[%%a] ", ""),
    ("", "@", ""),
    ("", "%", ""),
    ("", "%let", ""),
    ("[", "%", "let"),
    ("", "let%", ""),
    ("", ";%a", ""),
    ("", ";;", ""),
    ("", ";", ""),
    ("", "\"", ""),
    ("", "\"\"", ""),
    ("", "'", ""),
    ("", "'\\", ""),
    ("", "a'", ""),
    ("", "''a", ""),
    ("", "{", ""),
    ("", "{|", ""),
    ("", "{a|", ""),
    ("{a|", "|a", ""),
    ("", "{a", ""),
    ("", "{%a ", ""),
    ("", "{%", ""),
    ("", "(*", ""),
    ("", "(* *)", ""),
    ("", "(*)", ""),
    ("(*", "'", "*)"),
    ("(*", "{a", "*)"),
    ("(*", "\"\"", "*)"),
    ("", "`", ""),
    ("", "`A ", ""),
    ("", "1.", ""),
    ("", "1e+", ""),
    ("", "a.", ""),
    ("", "a", ""),
    ("", "é", ""),
    ("", "\u{a0}", ""),
    ("", "#", ""),
    ("", "#if\n", ""),
    ("", "#if \\\n", ""),
    ("", "#if a ", ""),
    ("", "\\", ""),
    ("", "->", ""),
    ("", "-> .", ""),
    ("", "\n", ""),
];

/// Pieces that open, continue or close a form, for [`pairs_timing`].
const PIECES: &[&str] = &[
    "\"",
    "'",
    "'a",
    "'a'",
    "\\",
    "{|",
    "|}",
    "{a",
    "{%a ",
    "{é|",
    "|é}",
    "{É|",
    "(*",
    "*)",
    "\n",
    "\r\n",
    " ",
    "`",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    "[@a ",
    "\\#type ",
    "(::) ",
    "as ",
    "; [@a] ",
    "\n# 1 \"a\"\n",
    "[@@a]",
    "[@@@a]",
    "[%a ",
    "[%%a ",
    "%a",
    ".",
    ";",
    ";;",
    ", ",
    " = ",
    " : ",
    " | ",
    "<",
    ">",
    " -> ",
    "a",
    "a ",
    "A ",
    "A of ",
    "_ ",
    "1.",
    "é",
    "#if ",
    "#",
    "let ",
    "let a = ",
    "let f x = ",
    "let a, ",
    "let (",
    " and ",
    " in ",
    "type t = ",
    "type t = { ",
    "type t += ",
    "type ",
    "mutable ",
    "constraint ",
    "module M = ",
    "module M (X : ",
    "module type S = ",
    "module ",
    "with ",
    "struct ",
    "sig ",
    "object ",
    "begin ",
    "do ",
    "done ",
    " end ",
    "class c = ",
    "method m = ",
    "val x : ",
    "exception E of ",
    "external f : ",
    "include ",
    "function ",
    "true ",
];

/// What a run of pieces may stand in.
const HEADS: &[&str] = &[
    "",
    "module M = struct ",
    "module M = (",
    "type t = ",
    "type t = { ",
    "let a = ",
    "let ",
    "class c = object ",
    "val x : ",
    "(* ",
];

const HEADS_OF_RUNS: (&str, &str) = ("let a = (b ", ")\nlet b = 1");

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        OcamlExtractor.extract(&src);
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
    let scanners: &[Extract] = &[|s| OcamlExtractor.extract(s)];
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
                .spawn(move || OcamlExtractor.extract(&src).tokens.len())
                .unwrap();
            assert!(h.join().is_ok(), "{p:?}");
        }
    }
}

#[test]
fn metadata() {
    assert_eq!(OcamlExtractor.language(), "ocaml");
    assert_eq!(OcamlExtractor.extensions(), ["ml", "mli"]);
    assert!(OcamlExtractor.version().starts_with("ocaml-scan-1+tok"));
}

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &OcamlExtractor.extract(src));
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
        check(&src, &OcamlExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(let x = |let f a = |let f = fun |let rec g = |let \\( \\+ \\) a = |let a, b = |let \\(\\) = |let |let\\* x = |let%t \"n\" = |let\\[@i\\] |let open M in |let module M = |and |and b = |and\\* | in | in |type t = |type 'a t = |type t \\+= |type u = \\{ a : int; |type |A of int|A \\| B|\\| C |of \\{|mutable |module M = |module M : |module F\\(X : |module type S = |module |module type of |with type t = |struct |sig |end|end|end|begin |do |done|object |object\\(self\\) |method m = |method |val x : |val |class c = |class type |class virtual |inherit |initializer |exception E |external f : |open M |include |fun |function |match x with |if a then |else |try |-> |->|<|>|: |:: |:= |= |; |;;|;;\n|\\.|\\.\\.|\\[@a|\\[@@a\\]|\\[@@@a\\]|\\[%a |\\[%%a |%lwt |\\]|\\]|\\[|\\[\\||\\|\\]|\\(|\\(|\\)|\\)|\\{|\\}|'a|'a'|'\"'|'\\\\''|'|x'|`T|\"|\"s\\\\\"\"|\\{\\||\\|\\}|\\{i\\||\\|i\\}|\\(\\*|\\*\\)|\\(\\* c \\*\\)|1\\.|1e-3|0x1p\\+2|#if A\n|#else\n|#endif\n|#define B \\\\\n|#|\\\\#let |_|x |f |M\\.|M |é|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n|\n| | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &OcamlExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..6000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &OcamlExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..6000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &OcamlExtractor.extract(&src));
        check(&SHAPES[..a], &OcamlExtractor.extract(&SHAPES[..a]));
    }
}
