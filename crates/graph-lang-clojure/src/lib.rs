//! Clojure extractor (`.clj`, `.cljs`, `.cljc`) and, in [`edn`], one for its
//! data notation (`.edn`): token-stream scanners, not parsers.
//!
//! Tokens come from the shared tokenizer, except comments, strings, regexes,
//! characters and numbers, which [`lex`] finds first. [`reader`] groups them
//! into the elements of Clojure's reader: brackets, names and prefixes. A
//! definition is a list whose first name says so, at the top level of the
//! file:
//!
//! | Clojure | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `(ns a.b ...)`, to the next `ns` or the end of the file | Module | `ns` |
//! | `(def x ...)` / `(defonce x ...)` | Variable | the head |
//! | `(defn f ...)` / `(defn- f ...)` | Function | the head |
//! | `(defmacro m ...)` / `(definline f ...)` | Function | the head |
//! | `(defmulti area ...)` | Function | `defmulti` |
//! | `(defmethod area :circle [s] ...)`, named `area :circle` | Method | `defmethod` |
//! | `(deftest t ...)` | Function | `deftest` |
//! | `(defprotocol P ...)` / `(definterface I ...)` | Type | the head |
//! | `(defrecord R [a])` / `(deftype T [a])` / `(defstruct S :a)` | Type | the head |
//! | `(extend-type T ...)` / `(extend-protocol P ...)`, named `T` / `P` | Type | the head |
//! | a method in one of these types | Method | `method` |
//! | a field of a `defrecord` or `deftype` | Variable | `field` |
//! | `(s/def ::x ...)`, any `def` of a keyword | Other | `spec` |
//! | `(defxxx name ...)` with any other head that starts with `def` | Function if it has a parameter vector, else Other | `definition` |
//!
//! The namespace of a head does not matter (`s/defn`, `mu/defn` and
//! `clojure.core/defn` are `defn`), nor do a leading `>` and a trailing `+`,
//! `*` or `-` (`>defn`, `defrecord+`, `defmacro-`). Words that only start
//! with the same letters (`default-...`, `defer`, `defined?`, ...) define
//! nothing. The
//! rule for other heads finds what the macros of libraries define
//! (`defroutes`, `defstate`, `rum/defc`, `defspec`, `defproject`). One named
//! by a keyword or an HTTP method in capitals, and a path (`(defendpoint :get
//! "/path" ...)`, `(defendpoint GET "/path" ...)`), is `get /path`, `GET
//! /path`.
//!
//! A name loses its namespace and the colons of a keyword (`::a/b` is `b`);
//! the dispatch value of a `defmethod` is as written, at most 256
//! characters with the name. A definition spans its list and the metadata
//! before it, a field its metadata too. Each arity of a function is part of
//! the one symbol.
//!
//! Definitions are also found in `do`, `let`, `when`, `if`, `with-test`,
//! `dosync`, `locking`, macrovich's `deftime` and the like at
//! the top level, and in every branch of a reader conditional (`#?(:clj
//! ...)`, `#?@(:clj [...])`). They are not looked for in the bodies of
//! functions, `(comment ...)` blocks, quoted forms and forms discarded with
//! `#_`.
//!
//! An unterminated string sets `has_errors`, and the file then gets tokens
//! only. A list that never closes defines nothing, the lists in it do.
//!
//! Known limits: names a macro makes, names given as strings or quoted
//! (`(defscenario "x")`), a name or head that is itself a reader
//! conditional (only the methods of an `extend-type` or `extend-protocol`
//! are found then), `in-ns`, `declare`, `extend` with maps, and the methods of
//! `reify` and `proxy` are not symbols.
use graph_core::scan::code_index;
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass};

pub mod edn;
pub mod lex;
pub mod reader;

pub use edn::{EdnExtractor, EDN_LANG_KINDS};
use reader::{Form, Kind, Reader};

pub struct ClojureExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// `-` joins the words of a name, `//` and `/*` are not comments.
pub const CLOJURE_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    hyphen_idents: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the Clojure extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "ns",
    "def",
    "defonce",
    "defn",
    "defn-",
    "defmacro",
    "definline",
    "defmulti",
    "defmethod",
    "deftest",
    "defprotocol",
    "definterface",
    "defrecord",
    "deftype",
    "defstruct",
    "extend-type",
    "extend-protocol",
    "method",
    "field",
    "spec",
    "definition",
];

/// Heads whose arguments are read as top-level forms, with every head that
/// starts with `when-` or `if-` or ends with `-when` or `-if`.
const TRANSPARENT: &[&str] = &[
    "binding",
    "case",
    "catch",
    "cond",
    "condp",
    "do",
    "doseq",
    "dosync",
    "finally",
    "if",
    "let",
    "letfn",
    "locking",
    "loop",
    "try",
    "when",
    "with-redefs",
    "with-test",
];

/// The names of endpoints that are HTTP methods: `(defendpoint GET "/path")`.
const HTTP_METHODS: &[&str] = &[
    "ANY", "CONNECT", "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE",
];

/// Words that start with `def` and define nothing, as the first word of a
/// head: `default-value` and `deferred`, but not `defendpoint` or `deferror`.
const NOT_DEFINING: &[&str] = &[
    "default",
    "defaults",
    "defeat",
    "defect",
    "defects",
    "defend",
    "defer",
    "deferred",
    "defers",
    "deficit",
    "defined",
    "defines",
    "defining",
    "definite",
    "definitely",
    "definition",
    "definitions",
    "deflate",
    "deflated",
];

/// Clojure's special forms, keywords at the head of a list.
const SPECIAL_FORMS: &[&str] = &[
    "catch", "def", "do", "finally", "fn", "if", "let", "loop", "new", "quote", "recur", "throw",
    "try", "var",
];

/// Longest name of a symbol, in characters.
const MAX_NAME: usize = 256;

impl Extractor for ClojureExtractor {
    fn language(&self) -> &str {
        "clojure"
    }

    fn extensions(&self) -> &[&str] {
        &["clj", "cljs", "cljc"]
    }

    fn version(&self) -> String {
        format!("clojure-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        extraction(source, |r| {
            let mut s = Scanner {
                r,
                work: Vec::new(),
                out: Vec::new(),
            };
            s.file();
            s.out
        })
    }
}

/// Tokens of `source` with its keywords marked, and what `symbols` finds.
fn extraction(source: &str, symbols: impl Fn(&Reader) -> Vec<SymbolDecl>) -> Extraction {
    let (mut tokens, has_errors) = lex::tokenize(source);
    let code = code_index(&tokens, &[TokenClass::Comment]);
    let reader = Reader::new(code.iter().map(|&i| &tokens[i]).collect());
    let mut out = if has_errors {
        Vec::new()
    } else {
        symbols(&reader)
    };
    out.sort_by_key(|s| (s.span.start, std::cmp::Reverse(s.span.end)));
    let keywords: Vec<usize> = (0..reader.elems.len())
        .filter(|&e| {
            let x = &reader.elems[e];
            let word = x.kind == Kind::Atom && x.first == x.last;
            word && match reader.toks[x.first].text.as_str() {
                "true" | "false" | "nil" => true,
                w => SPECIAL_FORMS.contains(&w) && e > 0 && reader.is_open(e - 1, "("),
            }
        })
        .map(|e| code[reader.elems[e].first])
        .collect();
    for i in keywords {
        tokens[i].class = TokenClass::Keyword;
    }
    Extraction {
        symbols: out,
        tokens,
        has_errors,
    }
}

/// Part of a name after its namespace: `join` of `str/join`, `/` of `/`.
fn local(name: &str) -> &str {
    match name.rsplit_once('/') {
        Some((ns, "")) if ns.ends_with('/') => "/",
        Some((_, last)) if !last.is_empty() => last,
        _ => name,
    }
}

/// `name` cut to [`MAX_NAME`] characters.
fn cut(mut name: String) -> String {
    if let Some((at, _)) = name.char_indices().nth(MAX_NAME) {
        name.truncate(at);
        name.truncate(name.trim_end().len());
    }
    name
}

/// What the lists in a range may be.
#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    /// Definitions.
    Defs,
    /// Methods of a type.
    Methods,
}

/// Elements `[lo, hi)` still to be read.
struct Work {
    lo: usize,
    hi: usize,
    ctx: Ctx,
    /// In the list of a `#?@`, whose vectors hold the forms.
    splice: bool,
}

struct Scanner<'a> {
    r: &'a Reader<'a>,
    work: Vec<Work>,
    out: Vec<SymbolDecl>,
}

impl Scanner<'_> {
    fn file(&mut self) {
        let n = self.r.elems.len();
        // The last `ns` of the top level, and the last element before `lo`.
        let mut ns: Option<(String, usize)> = None;
        let mut lo = 0;
        while let Some(f) = self.r.form(lo, n) {
            lo = f.end;
            if let Some(name) = self.ns(&f) {
                if let Some((name, first)) = ns.replace((name, f.start)) {
                    self.push(name, SymbolKind::Module, "ns", first, f.start - 1);
                }
                continue;
            }
            self.top(&f, Ctx::Defs, false);
            self.drain();
        }
        if let Some((name, first)) = ns {
            self.push(name, SymbolKind::Module, "ns", first, n - 1);
        }
    }

    fn drain(&mut self) {
        while let Some(w) = self.work.pop() {
            let mut lo = w.lo;
            while let Some(f) = self.r.form(lo, w.hi) {
                lo = f.end;
                if let Some(name) = self.ns(&f) {
                    self.push(name, SymbolKind::Module, "ns", f.start, f.end - 1);
                } else {
                    self.top(&f, w.ctx, w.splice);
                }
            }
        }
    }

    /// The name of the `(ns name ...)` form `f`.
    fn ns(&self, f: &Form) -> Option<String> {
        let (lo, hi) = self.list(f)?;
        let head = self.r.form(lo, hi)?;
        if self.r.atom(&head)? != "ns" {
            return None;
        }
        self.r
            .atom(&self.r.form(head.end, hi)?)
            .filter(|n| is_name(n))
    }

    /// The contents of the form `f` if it is a plain, closed list.
    fn list(&self, f: &Form) -> Option<(usize, usize)> {
        if f.quoted || f.conditional || !self.r.is_open(f.base, "(") {
            return None;
        }
        self.r.closes[f.base].map(|x| (f.base + 1, x))
    }

    /// Reads the form `f`, found where `ctx` says.
    fn top(&mut self, f: &Form, ctx: Ctx, splice: bool) {
        if f.quoted {
            return;
        }
        // A bracket that never closes is a form of its own, so what follows
        // it is read as if it was not there.
        let Some(close) = self.r.closes[f.base] else {
            return;
        };
        let work = |splice| Work {
            lo: f.base + 1,
            hi: close,
            ctx,
            splice,
        };
        if f.conditional {
            if self.r.is_open(f.base, "(") {
                self.work.push(work(f.splice));
            }
            return;
        }
        if splice && self.r.is_open(f.base, "[") {
            self.work.push(work(false));
            return;
        }
        let Some((lo, hi)) = self.list(f) else {
            return;
        };
        let Some(head) = self.r.form(lo, hi) else {
            return;
        };
        let Some(name) = self.r.atom(&head) else {
            return;
        };
        if ctx == Ctx::Methods {
            self.method(f, &head, &name, hi);
        } else {
            self.definition(f, &head, local(&name), hi);
        }
    }

    /// `(name [args] ...)` or `(name ([args] ...) ...)` in a type.
    fn method(&mut self, f: &Form, head: &Form, name: &str, hi: usize) {
        let Some(args) = self.r.form(head.end, hi) else {
            return;
        };
        let vector = self.r.is_open(args.base, "[")
            || (self.r.is_open(args.base, "(") && self.r.is_open(args.base + 1, "["));
        if vector && !args.quoted && is_name(name) {
            let name = local(name).to_string();
            self.push(name, SymbolKind::Method, "method", f.start, f.end - 1);
        }
    }

    /// The list `f` whose first name, without its namespace, is `head`.
    fn definition(&mut self, f: &Form, head_form: &Form, head: &str, hi: usize) {
        let transparent = |h: &str| {
            TRANSPARENT.contains(&h)
                || h.starts_with("when-")
                || h.starts_with("if-")
                || h.ends_with("-when")
                || h.ends_with("-if")
        };
        // macrovich's `(deftime (defmacro ...) ...)`, not a `(deftime name ...)`.
        let block = matches!(head, "deftime" | "usetime")
            && (self.r.form(head_form.end, hi)).is_some_and(|x| self.r.is_open(x.base, "("));
        if transparent(head) || block {
            self.work.push(Work {
                lo: head_form.end,
                hi,
                ctx: Ctx::Defs,
                splice: false,
            });
            return;
        }
        let word = head.strip_prefix('>').unwrap_or(head);
        let word = word.trim_end_matches(['+', '*']);
        let extend = matches!(word, "extend-type" | "extend-protocol");
        let letters = word.find(|c: char| !c.is_ascii_lowercase());
        let first_word = &word[..letters.unwrap_or(word.len())];
        if !(extend || word.starts_with("def")) || NOT_DEFINING.contains(&first_word) {
            return;
        }
        let Some(n) = self.r.form(head_form.end, hi) else {
            return;
        };
        if n.conditional && extend {
            // `(extend-type #?(:clj A :cljs B) P (m [x]))` has no one name.
            self.methods(n.end, hi);
            return;
        }
        if n.quoted || n.conditional {
            return;
        }
        let atom = self.r.atom(&n);
        let (first, last) = (f.start, f.end - 1);
        if word == "extend-type" {
            // The type may be an expression: `(Class/forName "[B")`.
            let name = match &atom {
                Some(a) => local(a).to_string(),
                None => self.text(&n),
            };
            if !name.is_empty() {
                self.push(name, SymbolKind::Type, "extend-type", first, last);
                self.methods(n.end, hi);
            }
            return;
        }
        let Some(atom) = atom else { return };
        if atom.starts_with(':') {
            let name = local(atom.trim_start_matches(':'));
            if !is_name(name) {
                return;
            }
            match word {
                "def" => self.push(name.to_string(), SymbolKind::Other, "spec", first, last),
                _ if KNOWN.iter().any(|k| k.0 == word) => {}
                _ => {
                    let name = self.endpoint(name, &n, hi);
                    self.other(name, &n, first, last, hi);
                }
            }
            return;
        }
        if !is_name(&atom) {
            return;
        }
        let name = local(&atom).to_string();
        if word == "defmethod" {
            let Some(d) = self.r.form(n.end, hi) else {
                return;
            };
            let name = format!("{name} {}", self.text(&d));
            self.push(name, SymbolKind::Method, "defmethod", first, last);
            return;
        }
        // `defmacro-`, `def-`: private, as `defn-` is.
        let base = word.strip_suffix('-').unwrap_or(word);
        let known = |w: &str| KNOWN.iter().find(|k| k.0 == w);
        let Some(&(lang_kind, kind)) = known(word).or_else(|| known(base)) else {
            let name = if HTTP_METHODS.contains(&name.as_str()) {
                self.endpoint(&name, &n, hi)
            } else {
                name
            };
            self.other(name, &n, first, last, hi);
            return;
        };
        self.push(name, kind, lang_kind, first, last);
        match lang_kind {
            "defprotocol" | "definterface" | "extend-protocol" => self.methods(n.end, hi),
            "defrecord" | "deftype" => {
                let mut at = n.end;
                while let Some(v) = self.r.form(at, hi) {
                    at = v.end;
                    if self.r.is_open(v.base, "[") {
                        self.fields(&v);
                        break;
                    }
                }
                self.methods(at, hi);
            }
            _ => {}
        }
    }

    /// The name of an endpoint, `name` with the path after it (`get /path`).
    /// Any other string there is a docstring.
    fn endpoint(&self, name: &str, n: &Form, hi: usize) -> String {
        let path = self.r.form(n.end, hi).map(|p| self.text(&p));
        match path.filter(|p| p.starts_with("\"/")) {
            Some(p) => format!("{name} {}", p.trim_matches('"').trim()),
            None => name.to_string(),
        }
    }

    /// A definition by a macro this extractor does not know. It is a
    /// function if a vector follows the name that is not the last form and
    /// has no keyword before it, other than the `:-` of a type.
    fn other(&mut self, name: String, n: &Form, first: usize, last: usize, hi: usize) {
        let mut kind = SymbolKind::Other;
        let mut at = n.end;
        while let Some(x) = self.r.form(at, hi) {
            at = x.end;
            if self.r.is_open(x.base, "[") {
                if self.r.form(at, hi).is_some() {
                    kind = SymbolKind::Function;
                }
                break;
            }
            match self.r.atom(&x) {
                Some(a) if a == ":-" => {
                    at = self.r.form(at, hi).map_or(at, |t| t.end);
                }
                Some(a) if a.starts_with(':') => break,
                _ => {}
            }
        }
        self.push(name, kind, "definition", first, last);
    }

    fn methods(&mut self, lo: usize, hi: usize) {
        self.work.push(Work {
            lo,
            hi,
            ctx: Ctx::Methods,
            splice: false,
        });
    }

    /// The fields in the vector `v`.
    fn fields(&mut self, v: &Form) {
        let Some(close) = self.r.closes[v.base] else {
            return;
        };
        let mut at = v.base + 1;
        while let Some(x) = self.r.form(at, close) {
            at = x.end;
            let Some(name) = self.r.atom(&x) else {
                continue;
            };
            if name == ":-" {
                // A type (plumatic/schema, malli).
                at = self.r.form(at, close).map_or(at, |t| t.end);
            } else if is_name(&name) {
                self.push(name, SymbolKind::Variable, "field", x.start, x.end - 1);
            }
        }
    }

    /// The code of the form `f`, on one line.
    fn text(&self, f: &Form) -> String {
        let (a, b) = (self.r.elems[f.start].first, self.r.elems[f.end - 1].last);
        let mut out = String::new();
        let mut len = 0;
        for t in a..=b {
            let token = &self.r.toks[t].text;
            for (k, word) in token.split_whitespace().enumerate() {
                if k > 0 || (t > a && !self.r.adjacent(t - 1, t)) {
                    out.push(' ');
                }
                out.push_str(word);
            }
            len += token.len();
            if len > 4 * MAX_NAME {
                break;
            }
        }
        out.trim().to_string()
    }

    /// A symbol over the elements `first..=last`.
    fn push(&mut self, name: String, kind: SymbolKind, lang_kind: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl::new(
            cut(name),
            kind,
            Some(lang_kind.to_string()),
            self.r.span(first, last),
        ));
    }
}

/// The heads with a `lang_kind` of their own and a plain name, and what they
/// define.
const KNOWN: &[(&str, SymbolKind)] = &[
    ("def", SymbolKind::Variable),
    ("defonce", SymbolKind::Variable),
    ("defn", SymbolKind::Function),
    ("defn-", SymbolKind::Function),
    ("defmacro", SymbolKind::Function),
    ("definline", SymbolKind::Function),
    ("defmulti", SymbolKind::Function),
    ("deftest", SymbolKind::Function),
    ("defprotocol", SymbolKind::Type),
    ("definterface", SymbolKind::Type),
    ("defrecord", SymbolKind::Type),
    ("deftype", SymbolKind::Type),
    ("defstruct", SymbolKind::Type),
    ("extend-protocol", SymbolKind::Type),
];

/// Whether an atom can be a defined name: no number, keyword, literal value
/// or reader form.
fn is_name(a: &str) -> bool {
    let digits = a.trim_start_matches(['+', '-']);
    !(a.is_empty()
        || a.starts_with([':', '#', '\'', '%'])
        || digits.starts_with(|c: char| c.is_ascii_digit())
        || matches!(a, "nil" | "true" | "false" | "&" | "."))
}

#[cfg(test)]
mod tests;
