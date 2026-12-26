use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.clj");

fn run(src: &str) -> Extraction {
    let out = ClojureExtractor.extract(src);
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
            ("demo.shapes", Module, "ns"),
            ("max-sides", Variable, "def"),
            ("*scale*", Variable, "def"),
            ("prefix", Variable, "def"),
            ("registry", Variable, "defonce"),
            ("sides", Other, "spec"),
            ("name", Other, "spec"),
            ("Shape", Type, "defprotocol"),
            ("area", Method, "method"),
            ("describe!", Method, "method"),
            ("Named", Type, "definterface"),
            ("getName", Method, "method"),
            ("Circle", Type, "defrecord"),
            ("radius", Variable, "field"),
            ("label", Variable, "field"),
            ("area", Method, "method"),
            ("describe!", Method, "method"),
            ("toString", Method, "method"),
            ("Box", Type, "deftype"),
            ("w", Variable, "field"),
            ("h", Variable, "field"),
            ("area", Method, "method"),
            ("java.util.Date", Type, "extend-type"),
            ("area", Method, "method"),
            ("describe!", Method, "method"),
            ("Shape", Type, "extend-protocol"),
            ("area", Method, "method"),
            ("area", Method, "method"),
            ("->circle", Function, "defn"),
            ("valid?", Function, "defn-"),
            ("old+new*", Function, "defn"),
            ("with-shape", Function, "defmacro"),
            ("render", Function, "defmulti"),
            ("render :circle", Method, "defmethod"),
            ("render [:box ::small]", Method, "defmethod"),
            ("print-method Circle", Method, "defmethod"),
            ("on-jvm", Function, "defn"),
            ("on-js", Function, "defn"),
            ("a", Variable, "def"),
            ("b", Variable, "def"),
            ("in-do", Function, "defn"),
            ("in-when", Variable, "def"),
            ("in-let", Function, "defn"),
            ("area-test", Function, "deftest"),
            ("app", Other, "definition"),
            ("page", Function, "definition"),
            ("typed", Function, "defn"),
            ("demo.other", Module, "ns"),
            ("/", Variable, "def"),
            ("last-one", Variable, "def"),
        ]
    );
    let ns = &s[0].3;
    assert!(ns.starts_with("(ns ^{") && ns.ends_with("(defined? app)"));
    assert!(find(&s, "demo.other").3.ends_with("\"2020-01-01\")"));
    assert_eq!(find(&s, "label").3, "^:unused ^String label");
    assert_eq!(find(&s, "h").3, "^long h");
    assert_eq!(find(&s, "max-sides").3, "(def ^:private max-sides 0xFF)");
    assert!(find(&s, "old+new*").3.starts_with("^:deprecated\n(defn"));
    assert_eq!(find(&s, "on-js").3, "(defn on-js [] 2)");
    assert_eq!(find(&s, "b").3, "(def b #:demo{:x 1})");
}

#[test]
fn lexical_forms() {
    let lit = |s: &str| of_class(s, TokenClass::Literal);
    assert_eq!(
        lit(r#"\a \newline \u0041 \( \" \\ \; \é \o101 "a\"b" #"a\"(" \,"#),
        [
            "\\a",
            "\\newline",
            "\\u0041",
            "\\(",
            "\\\"",
            "\\\\",
            "\\;",
            "\\é",
            "\\o101",
            "\"a\\\"b\"",
            "#\"a\\\"(\"",
            "\\,"
        ]
    );
    assert_eq!(lit("[\\  \\(a\\)]"), ["\\ ", "\\(", "\\)"]);
    assert_eq!(texts("\\\n\\\r\n"), ["\\", "\\"]);
    assert_eq!(
        lit("1 -1 1.5 1e-3 1.5E+3 22/7 16rFF 0xFe-1 1N 1.5M x1 a-1 1. 1/x"),
        ["1", "1", "1.5", "1e-3", "1.5E+3", "22/7", "16rFF", "0xFe", "1", "1N", "1.5M", "1", "1"]
    );
    assert_eq!(
        texts("foo-bar! *a-b* str/join ->x a->b x- a--b a_1 -a x*2 // c /* d"),
        [
            "foo-bar", "!", "*", "a-b", "*", "str", "/", "join", "-", ">", "x", "a", "-", ">", "b",
            "x", "-", "a", "-", "-", "b", "a_1", "-", "a", "x", "*", "2", "/", "/", "c", "/", "*",
            "d"
        ]
    );
    assert_eq!(
        texts("#_a #_ b 'c `d ~@e x' 'y'"),
        ["#_", "a", "#_", "b", "'", "c", "`", "d", "~", "@", "e", "x", "'", "'", "y", "'"]
    );
    assert_eq!(texts("; a \"\n#! b (\r\nc"), ["; a \"", "#! b (", "c"]);
    assert_eq!(
        of_class("(if true (do nil) (let [if false] :do do-it do! (foo/if x) (fn* []))) 'def (def true? 1)", TokenClass::Keyword),
        ["if", "true", "do", "nil", "let", "false", "def"]
    );
}

#[test]
fn errors_give_tokens_only() {
    for src in ["(def x \"a)", "(def x #\"a)", "(def x \\\" \")"] {
        assert!(errors(&format!("(def y 1)\n{src}\n(def z 1)\n")), "{src}");
    }
    for src in ["(def x", ")", "(defn f [)", "{(]", "#", "\\", "(def x 1))"] {
        assert!(!errors(src), "{src}");
        assert_eq!(
            syms(&format!("{src}\n\n(def g 1)")).last().unwrap().0,
            "g",
            "{src}"
        );
    }
}

/// Brackets that do not match cost only the list they stand in.
#[test]
fn unbalanced_brackets() {
    assert_eq!(
        list("(defn f [x] (g x)\n(def y 1)\n(def z 2)"),
        "y/def z/def"
    );
    assert_eq!(list("(defn f [x) 1)\n(def y 1)"), "f:f/defn y/def");
    assert_eq!(list("(defn f [x] 1))\n(def y 1)"), "f:f/defn y/def");
    assert_eq!(list("(defrecord R [a b)\n(def y 1)"), "R/defrecord y/def");
    assert_eq!(list("(do (def x 1)\n(def y 1)"), "x/def y/def");
    assert_eq!(
        list("(defprotocol P (a [x]]) (b [y]))"),
        "P/defprotocol m:a/method m:b/method"
    );
    // A prefix without a form is not part of the next one.
    assert_eq!(syms("')\n(def y 1)")[0].3, "(def y 1)");
}

#[test]
fn definitions() {
    // The head's namespace, and libraries' variants of the core forms.
    assert_eq!(
        list("(clojure.core/defn a [])(s/defn b :- X [])(>defn c [])(>defn- d [])(p/defrecord+ E [x])(def* f 1)(defmacro- g [])(defn+ h [])"),
        "f:a/defn f:b/defn f:c/defn f:d/defn- E/defrecord x/field f/def f:g/defmacro f:h/defn"
    );
    assert_eq!(
        list("(def- a 1)(defconst b [1 2])(defc c [x] 1)(defui d {:a 1} \"doc\" [x] 1)(defproject e \"1\" :x [y] :z 1)(defx f :- [a] [x] 1)(deftask g [a b])"),
        "a/def b/definition f:c/definition f:d/definition e/definition f:f/definition g/definition"
    );
    assert_eq!(list("(definline a [x] x)(defstruct b :c :d)(defonce c 1)(defmacro d [])(defprotocol e)(definterface f)"), "f:a/definline b/defstruct c/defonce f:d/defmacro e/defprotocol f/definterface");
    assert_eq!(list("(reg/defevent :a/b [x] 1)(defevent ::c)(s/def ::d int?)(s/def :e.f/g int?)(s/def h/i int?)"), "f:b/definition c/definition d/spec g/spec i/def");
    assert_eq!(
        list("(api/defendpoint :get \"/a/:id\" [id] 1)(defendpoint :post \"a /b\" [a] 1)(defendpoint GET \"/b\" [] 1)(deferror e \"d\")(defaulted-to f)(defections g)"),
        "f:get /a/:id/definition f:post/definition f:GET /b/definition e/definition f/definition g/definition"
    );
    assert_eq!(
        list("(defendpoint GET \"/a\" [] 1)(x/defendpoint GET \"/b\" [] 1)(defendpoint ANY \"doc\" [] 1)(defroute home \"/c\")(defmacro PUT \"/d\" [])(defendpoint POST)"),
        "f:GET /a/definition f:GET /b/definition f:ANY/definition home/definition f:PUT/defmacro POST/definition"
    );
    assert_eq!(
        list("(clojure.test/with-test (defn wt [a] a) (is 1))(dosync (def a 1))(locking lock (def b 2))"),
        "f:wt/defn a/def b/def"
    );
    assert_eq!(list("(defendpoint :get \"/a \" [] 1)(defendpoint GET \"/b\\n \n\" [] 1)(defendpoint PUT \"/ \" [])"), "f:get /a/definition f:GET /b\\n/definition PUT //definition");
    // A type with no one name still has its methods.
    assert_eq!(
        list("(extend-type #?(:clj String :cljs string) P (m [x] 1) (n [x] 2))"),
        "m:m/method m:n/method"
    );
    assert_eq!(list("(extend-protocol #?(:clj P :cljs Q) String (m [x] 1))(defrecord #?(:clj A) [x] P (n [x] 1))"), "m:m/method");
    // macrovich
    assert_eq!(
        list("(macros/deftime (defmacro m [] 1) (defn- f [] 2))(macros/usetime (def a 1))(deftime noon 12)(usetime b)"),
        "f:m/defmacro f:f/defn- a/def noon/definition"
    );
    // Not definitions.
    for src in [
        "(default x)",
        "(default-x y [a] 1)",
        "(defer x)",
        "(deferred x)",
        "(defined? x)",
        "(deflate x)",
        "(defaultValue x)",
        "(definite x)",
        "(definitely x)",
        "(def)",
        "(def 1)",
        "(def -1 2)",
        "(def \"a\" 1)",
        "(def nil 1)",
        "(def ~x 1)",
        "(def 'x 1)",
        "(def @x 1)",
        "(def #'x 1)",
        "(def #?(:clj a) 1)",
        "#(def x 1)",
        "#=(def x 1)",
        "'(ns a)",
        "(extend-type 'a P (b [_]))",
        "(#?(:clj def) x 1)",
        "('def x 1)",
        "(\"def\" x 1)",
        "[def x 1]",
        "{def x}",
        "#{def x}",
        "def x 1",
        "(:def x 1)",
        "(undef x 1)",
        "(x def y 1)",
        "'(def x 1)",
        "`(def x 1)",
        "@(def x 1)",
        "#js (def x 1)",
        "~(def x 1)",
        "~@(def x 1)",
        "(comment (def x 1))",
        "(foo (def x 1))",
        "(defn :x [])",
        "(defrecord :x [])",
        "(defscenario \"x\" 1)",
        "(ns)",
        "(ns \"a\")",
        "(ns 'a)",
        "(in-ns 'a)",
        "(declare a)",
        "(extend T P {})",
        "(extend-type)",
        "(extend-protocol [a])",
        "(defmethod)",
        "(defmethod x)",
        "[(def x 1)]",
        "{:a (def x 1)}",
        "#?(:clj [(def x 1)])",
        "(fn [] (def x 1))",
        "(defn- 1 [])",
        "(def & 1)",
        "(let [(def x 1) 2])",
    ] {
        assert_eq!(list(src), "", "{src}");
    }
    assert_eq!(list("(def x)(def y \"doc\" 1)(def ns 1)(def def 2)(def a.b/c 3)(def a// 4)(def x' 1)(def %1 2)(def a:b 3)"), "x/def y/def ns/def def/def c/def / /def x'/def a:b/def".replace("/ /def", "//def"));
}

#[test]
fn methods_of_multimethods() {
    assert_eq!(
        names(&syms("(defmethod area :default [x] 1)\n(defmethod ig/init-key ::db [_ x] 1)\n(defmethod m [String  \"a\n  b\", 1] [a] 1)\n(defmethod m nil [_])(defmethod ^:x m ^:y 'z [_])(defmethod n #{1 2} [_])(defmethod n #:a{:b 1} [_])")),
        ["area :default", "init-key ::db", "m [String \"a b\", 1]", "m nil", "m ^:y 'z", "n #{1 2}", "n #:a{:b 1}"]
    );
    let long = syms(&format!("(defmethod m [{}] [_])", "é ".repeat(5000)));
    assert_eq!(long[0].0.chars().count(), 256);
    let long = syms(&format!("(defmethod mm [{}] [_])", "é ".repeat(5000)));
    assert_eq!(long[0].0.chars().count(), 255);
    assert!(long[0].3.len() > 10_000);
}

#[test]
fn types_and_their_methods() {
    assert_eq!(
        list("(defrecord R\n  [a b :- s/Str ^{:x [1]} c :- [X] ^long d]\n  P (m [_]) (n ([_]) ([_ x])) (o) (p x) \"s\" (q \"d\" [_]))"),
        "R/defrecord a/field b/field c/field d/field m:m/method m:n/method"
    );
    assert_eq!(
        list("(deftype T \"doc\" [a] (m [_]) (m [_ x]))"),
        "T/deftype a/field m:m/method m:m/method"
    );
    assert_eq!(list("(defprotocol P (a [_]) #?(:clj (b [_])) #?@(:cljs [(c [_]) (^X d [_])]) (e) #_(f [_]))"), "P/defprotocol m:a/method m:b/method m:c/method m:d/method");
    assert_eq!(
        list("(extend-type (Class/forName \"[B\") P (m [_]))(extend-type nil P (m [_]))(extend-type js/Date P)(extend-protocol a/P T (m [_]) (Class/forName \"x\") (n [_]))"),
        "(Class/forName \"[B\")/extend-type m:m/method nil/extend-type m:m/method Date/extend-type P/extend-protocol m:m/method m:n/method"
    );
    // No methods outside types, no definitions in them.
    assert_eq!(
        list("(m [this] 1)(defrecord R [] P (def [x] 1) (defn f [x] 1))"),
        "R/defrecord m:def/method"
    );
}

/// Metadata before a definition and before its name.
#[test]
fn metadata_prefixes() {
    for m in [
        "^:a ",
        "^{:a (def x 1)} ",
        "^String ",
        "^:a ^:b ",
        "^{:a 1}\n  ^\"[B\" ",
        "#^String ",
        "^:a #_z ",
        "^^:q {:a 1} ",
        "^ :a ",
    ] {
        let s = syms(&format!("(def {m}foo 1)"));
        assert_eq!(names(&s), ["foo"], "{m}");
        let s = syms(&format!("{m}(defn {m}foo [] 1) (def b 2)"));
        assert_eq!(names(&s), ["foo", "b"], "{m}");
        assert!(s[0].3.starts_with(m.trim_end()), "{m}");
    }
}

#[test]
fn nested_definitions_and_discards() {
    let all = "(def a 1) (when-let [b 1] (def c 1)) (if-foo x (def d 1) (def e 1)) (compile-if (x) (do (defn f [])) (def g 1)) (try (def h 1) (catch E e (def i 1)) (finally (def j 1))) (cond x (def k 1)) (binding [*x* 1] (def l 1)) (jvm-when x (def n 1)) (doseq [x y] (def m 1))";
    assert_eq!(
        names(&syms(all)),
        ["a", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "n", "m"]
    );
    assert_eq!(list("#_(def a 1) (def b 1) #_ #_ (def c 1) (def d 1) (def e 1) #_:x (def f 1) #_^:m (def g 1) (def h 1)"), "b/def e/def f/def h/def");
    assert_eq!(
        list("#_#?(:clj (def a 1)) (def b 1) #_#js {:a 1} (def c 1) #_'x (def d 1)"),
        "b/def c/def d/def"
    );
    assert_eq!(
        list("#?(:clj (def a 1) :cljs (do (def b 1)) :default #?@(:x [(def c 1)]))"),
        "a/def b/def c/def"
    );
    assert_eq!(
        list("#?@(:clj [(def a 1) [(def b 1)]] :cljs (def c 1))"),
        "a/def c/def"
    );
    assert_eq!(list("#? (:clj (def a 1)) #?\n@(:clj (def b 1))"), "a/def");
}

#[test]
fn namespaces() {
    let s = syms("(def a 1)\n(ns x.y (:require z))\n(def b 1)\n#_c\n(ns q)\n(def d 1) ; end\n");
    assert_eq!(names(&s), ["a", "x.y", "b", "q", "d"]);
    assert_eq!(s[1].3, "(ns x.y (:require z))\n(def b 1)\n#_c");
    assert_eq!(s[3].3, "(ns q)\n(def d 1)");
    let s = syms("#?(:clj (ns a) :cljs (ns b))\n(def c 1)");
    assert_eq!((s[0].3.as_str(), s[1].3.as_str()), ("(ns a)", "(ns b)"));
    assert_eq!(names(&s), ["a", "b", "c"]);
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}(def é \"né\")\r\n(defn 名!\u{a0}[]\r\n  \\é)\r\n(def,→x,1)\r\n(def a\u{2028}1)\r\n";
    let s = syms(src);
    assert_eq!(names(&s), ["é", "名!", "→x", "a"]);
    assert_eq!(s[1].3, "(defn 名!\u{a0}[]\r\n  \\é)");
    assert_eq!(s[2].3, "(def,→x,1)");
}

/// The keys of an EDN root map.
fn keys(src: &str) -> String {
    let out = EdnExtractor.extract(src);
    check_edn(src, &out);
    out.symbols
        .iter()
        .map(|s| s.name.clone())
        .collect::<Vec<_>>()
        .join(" ")
}

fn check_edn(src: &str, out: &Extraction) {
    let plain = ClojureExtractor.extract(src);
    assert_eq!(out.tokens, plain.tokens);
    assert_eq!(out.has_errors, plain.has_errors);
    let spans: Vec<Span> = out.symbols.iter().map(|s| s.span).collect();
    assert!(nesting(&spans).into_iter().all(|d| d <= 3), "{src:?}");
    let start = |x| out.tokens.iter().any(|t| t.span.start == x);
    let end = |x| out.tokens.iter().any(|t| t.span.end == x);
    for s in &out.symbols {
        assert_eq!(s.lang_kind.as_deref(), Some("key"));
        assert!(EDN_LANG_KINDS.contains(&"key") && s.kind == SymbolKind::Variable);
        assert!(!s.name.is_empty() && s.name.trim() == s.name);
        assert!(
            src.len() > 10_000 || (start(s.span.start) && end(s.span.end)),
            "{s:?}"
        );
    }
}

#[test]
fn edn() {
    assert_eq!(
        keys("; deps\n{:paths [\"src\" {:no 1}]\n :deps {org.clojure/clojure {:mvn/version \"1.11\" :x {:too-deep 1}}\n        b #_{:q 1} {:local/root \"..\"}}\n #_:gone #_{:a 1}\n \"s t\" 1, 2 {:in-number 1}, [k] {:in-vector 1}, nil 3, \\a 4, ::own 5 :last nil}"),
        "paths deps org.clojure/clojure mvn/version x b local/root s t own last"
    );
    let out = EdnExtractor.extract("{:a {:b 1}, :c #x/y {:d 2}}");
    let src = "{:a {:b 1}, :c #x/y {:d 2}}";
    let spans: Vec<_> = out
        .symbols
        .iter()
        .map(|s| &src[s.span.start as usize..s.span.end as usize])
        .collect();
    assert_eq!(spans, [":a {:b 1}", ":b 1", ":c #x/y {:d 2}", ":d 2"]);
    assert_eq!(keys("#a/tag ^:m {:a 1}"), "a");
    assert_eq!(keys("#:p{:a 1}"), "a");
    assert_eq!(keys("{:a #{:b 1} :c #:d{:e 1}}"), "a c e");
    for src in [
        "",
        "[{:a 1}]",
        "({:a 1})",
        ":a {:b 1}",
        "{:a",
        "{:a}",
        "{:a 1",
        "(def x 1)",
        "{\"\" 1 \" \" 2 : 3}",
        "#{:a 1 :b 2}",
        "#t #{:a 1}",
        "{#inst \"2020\" 1 'b 2 #{c} 3}",
    ] {
        assert_eq!(keys(src), "", "{src}");
    }
    assert!(EdnExtractor.extract("{:a \"b}").has_errors);
    assert_eq!(EdnExtractor.language(), "edn");
    assert_eq!(EdnExtractor.extensions(), ["edn"]);
    assert!(EdnExtractor.version().starts_with("edn-scan-1+tok"));
}

#[test]
fn edn_caps() {
    let level = |n: usize, inner: &str| {
        let body: String = (0..n).map(|i| format!(":k{i} {inner}\n")).collect();
        format!("{{{body}}}")
    };
    let count = |src: &str| {
        let out = EdnExtractor.extract(src);
        check_edn(src, &out);
        out.symbols.len()
    };
    assert_eq!(count(&level(6_000, "1")), edn::MAX_SYMBOLS);
    assert_eq!(
        count(&format!("{{:a {}}}", level(6_000, "1"))),
        edn::MAX_SYMBOLS
    );
    assert_eq!(
        count(&format!("{{:a {{:b {}}}}}", level(6_000, "1"))),
        edn::MAX_DEEP
    );
    // The keys of the first levels are found after the budget of the third.
    assert_eq!(count(&level(1_500, "{:a {:b 1}}")), 2 * 1_500 + 666);
}

/// Brackets and prefixes nested ever deeper: no recursion.
#[test]
fn deep_nesting_is_bounded() {
    for (open, close) in [
        ("(do ", ")"),
        ("[", "]"),
        ("{:a ", "}"),
        ("(when-x ", ")"),
        ("#?(:clj ", ")"),
        ("#?@(:clj [", "])"),
        ("#_", ""),
        ("^", ""),
        ("'", ""),
        ("(defrecord R [] ", ")"),
        ("#a ", ""),
    ] {
        let src = format!(
            "{}1{}\n1 (def g 1)",
            open.repeat(100_000),
            close.repeat(100_000)
        );
        for scan in [
            |s: &str| ClojureExtractor.extract(s),
            |s: &str| EdnExtractor.extract(s),
        ] {
            let src = src.clone();
            let h = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn(move || scan(&src).symbols.last().map(|s| s.name.clone()))
                .unwrap();
            let last = h.join().unwrap();
            let expect = last.as_deref().is_none_or(|n| ["g", "R", "a"].contains(&n));
            assert!(expect, "{open}: {last:?}");
        }
    }
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("", "(def a 1)\n", ""),
    ("(ns a)", "(def a 1)\n", ""),
    ("", "(ns a)\n", ""),
    ("", "(ns a ", ""),
    ("", "(def ", ""),
    ("", "(def a ", ""),
    ("", "(do ", ""),
    ("", "(do ", ")"),
    ("(do ", "(def a 1)\n", ")"),
    ("", "(do [a] ", ""),
    ("", "(when-", ""),
    ("", "#?(", ""),
    ("", "#?@([", ""),
    ("#?@(:clj [", "(def a 1)\n", "])"),
    ("", "#?", ""),
    ("", "#?@", ""),
    ("", "#_", ""),
    ("", "#_ ", "(def a 1)"),
    ("", "#_a ", ""),
    ("", "#_)", ""),
    ("(def ", "^", "a 1)"),
    ("(def ", "^:a ", "x 1)"),
    ("(def ", "^:a #_b ", "x 1)"),
    ("", "^", ""),
    ("", "^)", ""),
    ("", "^(", ""),
    ("", "^:a ", ""),
    ("", "'", ""),
    ("", "'a", ""),
    ("", "`~", ""),
    ("", "#", ""),
    ("", "# ", ""),
    ("", "#a ", ""),
    ("", "#a", ""),
    ("", "#'", ""),
    ("", "#:a{", ""),
    ("", "(", ""),
    ("", ")", ""),
    ("", "(", ")"),
    ("", "[(", ""),
    ("", "{(}", ""),
    ("", "(]", ""),
    ("", "\"", ""),
    ("", "\"\"", ""),
    ("", "#\"", ""),
    ("", "\\", ""),
    ("", "\\a", ""),
    ("\\", "a", ""),
    ("", "\\\"", ""),
    ("", ";", ""),
    ("", ";\n", ""),
    ("", ",", ""),
    ("", "a", ""),
    ("", "a ", ""),
    ("", "a-", ""),
    ("", "-", ""),
    ("", "--a", ""),
    ("", "a/", ""),
    ("(def ", "a/", " 1)"),
    ("(s/def ", ":", " 1)"),
    ("(def ", "a.", " 1)"),
    ("", ":a ", ""),
    ("", "1", ""),
    ("", "1.", ""),
    ("", "1e-", ""),
    ("", "é", ""),
    ("", "→", ""),
    ("", "\u{a0}", ""),
    ("", "(defmethod a ", ""),
    ("(defmethod a [", "a ", "] [])"),
    ("", "(defmethod a [b] ", ""),
    ("", "(defrecord R [", ""),
    ("(defrecord R [", "a ", "])"),
    ("(defrecord R [", ":- ", "])"),
    ("(defrecord R [] ", "(m [a]) ", ")"),
    ("(defprotocol P ", "(m [a]) ", ")"),
    ("(defprotocol P ", "#?(:clj ", ")"),
    ("", "(defrecord R [] ", ")"),
    ("", "(extend-type ", ""),
    ("", "(extend-type (a) ", ""),
    ("(defx a ", ":- ", ")"),
    ("(defx a ", "b ", ")"),
    ("", "(defx a ", ""),
    ("", "{:a ", ""),
    ("{", ":a 1 ", "}"),
    ("{", ":a {:b 1} ", "}"),
    ("{", "a", " 1}"),
    ("{:a ", "{:b ", "1}}"),
    ("", "\n", ""),
];

/// Pieces that open, continue or close a form, for [`pairs_timing`].
const PIECES: &[&str] = &[
    "\"",
    "#\"",
    "\\",
    "\\\"",
    ";",
    "\n",
    "\r\n",
    " ",
    ",",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    "#",
    "#_",
    "#?",
    "#?@",
    "#(",
    "#{",
    "#:a",
    "#'",
    "#a ",
    "^",
    "^:a ",
    "'",
    "`",
    "~",
    "~@",
    "@",
    ":",
    ":a ",
    ":- ",
    "a",
    "a ",
    "a-",
    "-",
    "/",
    "a/b",
    "1",
    "1.",
    "1e-",
    "é",
    "→",
    "nil ",
    "(def ",
    "(def a 1)",
    "(with-test ",
    "(deftime ",
    "(extend-type #?(:clj A) ",
    "(defx GET \"/a\" ",
    "(defn f [x] ",
    "(defmethod a ",
    "(defrecord R [",
    "(defrecord R [a] ",
    "(defprotocol P ",
    "(m [a] ",
    "(extend-type T ",
    "(defx a ",
    "(ns a ",
    "(ns a)",
    "(do ",
    "(when-x ",
    "(comment ",
    "#?(:clj ",
    "#?@(:clj [",
];

/// What a run of pieces may stand in.
const HEADS: &[&str] = &[
    "",
    "(ns a)\n",
    "(do ",
    "(def ",
    "(defmethod a ",
    "(defrecord R [",
    "(defprotocol P ",
    "(defx a ",
    "#?@(:clj [",
    "{:a ",
];

const HEADS_OF_RUNS: (&str, &str) = ("(def a ", ")\n(def b 1)");

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        ClojureExtractor.extract(&src);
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
    let scanners: &[Extract] = &[|s| ClojureExtractor.extract(s), |s| EdnExtractor.extract(s)];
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
                .spawn(move || ClojureExtractor.extract(&src).tokens.len())
                .unwrap();
            assert!(h.join().is_ok(), "{p:?}");
        }
    }
}

#[test]
fn metadata() {
    assert_eq!(ClojureExtractor.language(), "clojure");
    assert_eq!(ClojureExtractor.extensions(), ["clj", "cljs", "cljc"]);
    assert!(ClojureExtractor.version().starts_with("clojure-scan-1+tok"));
}

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &ClojureExtractor.extract(src));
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
        check(&src, &ClojureExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(\\(ns a\\.b |\\(ns |\\(def x |\\(def |\\(defn f \\[x\\] |\\(defn- |\\(defmacro m |\\(defmulti a |\\(defmethod a :b |\\(defmethod a \\[|\\(defprotocol P |\\(definterface |\\(defrecord R \\[a \\^b c\\] |\\(deftype |\\(extend-type T |\\(extend-protocol P |\\(s/def ::x |\\(rum/defc c |\\(deftest t |\\(defxyz |\\(default |\\(m \\[this\\] |\\(m \\(\\[|\\(do |\\(let \\[a 1\\] |\\(when-x |\\(comment |\\(if |#\\?\\(:clj |#\\?@\\(:clj \\[|#\\?|#_|#_ |#\\(|#\\{|#:a\\{|#'|##Inf|#inst |#js |#|\\^:p |\\^\\{:a 1\\} |\\^|'|`|~|~@|@|:k |::a/b |a/b |-> |\\*x\\* |v! |nil |true |1/2 |1e-3|-1 |x |foo-|-foo|\\\\a|\\\\\\(|\\\\\"|\\\\|\"|\"s\\\\\"\"|#\"\\(\"|; c\"|;|#!|, |\\(|\\(|\\)|\\)|\\)|\\)|\\[|\\]|\\]|\\{|\\}|\\}|é|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n|\n| | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &ClojureExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..6000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &ClojureExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..6000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &ClojureExtractor.extract(&src));
        check(&SHAPES[..a], &ClojureExtractor.extract(&SHAPES[..a]));
    }
}
