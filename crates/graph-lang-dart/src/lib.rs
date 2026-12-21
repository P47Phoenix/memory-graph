//! Dart extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer's default dialect, except strings
//! (with their `${...}` interpolations, raw and triple-quoted forms),
//! nesting block comments and identifiers holding `$`, which [`lex`] finds
//! first so a quote or brace inside an interpolation never derails the
//! scan. Declarations are found at file level and in class, mixin, enum and
//! extension bodies:
//!
//! | Dart | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `class` (any modifiers: `abstract`, `sealed`, `base`, `final`, `interface`) | Type | `class` |
//! | `mixin` / `mixin class` / `enum` | Type | `mixin` / `mixin class` / `enum` |
//! | `extension E on T` (unnamed: named `T`) | Type | `extension` |
//! | `extension type E(int i)` | Type | `extension type` |
//! | `typedef` | Type | `typedef` |
//! | an enum value | Constant | `enum value` |
//! | a constructor `C()`, `C.named()`, `const C()`, `new()`, `new named()` | Method | `constructor` |
//! | `factory C()`, `factory C.named()`, `factory()`, `factory named()` | Method | `factory` |
//! | a method / `get x` / `set x(v)` / `operator ==` in a body | Method | `method` / `getter` / `setter` / `operator` |
//! | a function / getter / setter at file level | Function | `function` / `getter` / `setter` |
//! | a field (also an extension type's representation field and a `final` / `var` parameter of a primary constructor, `class Point(final int x)`) / a top-level variable | Variable | `field` / `variable` |
//! | a `const` field or top-level variable | Constant | `const` |
//!
//! A constructor is named by its class (`Point`, `Point.origin`), also in
//! the declaring-constructor shorthand of primary constructors (Dart 3.13:
//! `new(...)`, `new origin(...)`, `factory(...)`, `factory make(...)`); an
//! untyped `factory() { }` in a class is read as that unnamed factory, though
//! it could be a method named `factory`. A
//! declaration's span runs from its first annotation or modifier through
//! its closing `}` or `;` (an arrow body `=> ...;` included). Bodies of
//! functions, constructors and accessors are not scanned (no local
//! functions or closures). A multi-declarator field (`int a, b;`) yields
//! one symbol, named by its first declarator; pattern declarations (`var
//! (a, b) = r;`) are not symbols. Bodies nested more than [`MAX_DEPTH`]
//! deep are not scanned (the outer declarations are kept). Unbalanced
//! brackets do not set `has_errors` (the scanner resynchronizes one token
//! later); an unterminated string, interpolation or comment does, and the
//! file then gets tokens only. `import`, `export`, `part` and `library`
//! directives are not symbols. Known limit: a closure that is the last
//! initializer right before a constructor's body (`C() : cb = () { ... } {
//! body(); }`) ends the constructor's span at the closure's `}`.
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

pub mod lex;

pub struct DartExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself.
pub const DART_TOKENIZER: TokenizerOptions = TokenizerOptions::DEFAULT;

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "class",
    "mixin",
    "mixin class",
    "enum",
    "extension",
    "extension type",
    "typedef",
    "enum value",
    "constructor",
    "factory",
    "method",
    "getter",
    "setter",
    "operator",
    "function",
    "field",
    "variable",
    "const",
];

/// Dart's reserved words. Built-in identifiers (`abstract`, `factory`,
/// `get`, `mixin`, `late`, ...) and contextual keywords (`async`, `await`,
/// `on`, ...) can be names and stay identifiers.
const KEYWORDS: &[&str] = &[
    "assert", "break", "case", "catch", "class", "const", "continue", "default", "do", "else",
    "enum", "extends", "false", "final", "finally", "for", "if", "in", "is", "new", "null",
    "rethrow", "return", "super", "switch", "this", "throw", "true", "try", "var", "void", "while",
    "with",
];

impl Extractor for DartExtractor {
    fn language(&self) -> &str {
        "dart"
    }

    fn extensions(&self) -> &[&str] {
        &["dart"]
    }

    fn version(&self) -> String {
        format!("dart-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        // A keyword right after `.` is a member name (`Foo.new`, `x.in`).
        mark_keywords(&mut tokens, KEYWORDS, |t, i| {
            i > 0 && t[i - 1].text == "." && t[i - 1].span.end == t[i].span.start
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// Symbols in Dart tokens (as produced by [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let mut s = Scanner {
        tokens,
        code: &code,
        out: Vec::new(),
        depth: 0,
        closes: code_close_table(tokens, &code),
        header_fails: RefCell::default(),
        semis: RefCell::default(),
    };
    s.body(0, code.len(), &Level::File);
    s.out
}

enum Level {
    /// File body: functions and top-level variables.
    File,
    /// Body of the named class, mixin, enum or extension.
    Type(String),
}

/// Modifiers that may precede `class` / `mixin`.
const CLASS_MODIFIERS: &[&str] = &[
    "abstract",
    "base",
    "final",
    "interface",
    "sealed",
    "augment",
    "macro",
];

/// Modifiers of members and top-level functions and variables.
const MEMBER_MODIFIERS: &[&str] = &[
    "external",
    "static",
    "const",
    "final",
    "late",
    "var",
    "covariant",
    "abstract",
    "augment",
];

const DIRECTIVES: &[&str] = &["import", "export", "part", "library"];

/// Deepest nesting of type bodies scanned. Deeper declarations are not
/// reported, their enclosing ones are: this bounds the recursion so
/// adversarial input cannot overflow the indexer thread's stack.
pub const MAX_DEPTH: usize = 64;

/// How a declaration ended.
#[derive(Clone, Copy)]
enum End {
    /// `{` at `open` closed by `}` at `close` (or the range end, exclusive,
    /// when unbalanced).
    Block { open: usize, close: usize },
    /// `;` at `at`; the header ends at `head` (an `=`, the `=` of `=>`, or
    /// the `;` itself).
    Semi { at: usize, head: usize, arrow: bool },
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    out: Vec<SymbolDecl>,
    depth: usize,
    /// [`code_close_table`] of `code`.
    closes: Vec<Option<usize>>,
    /// `(c, hi)` from which [`Scanner::header_end`] fails.
    header_fails: RefCell<HashSet<(usize, usize)>>,
    /// `(c, hi)` -> [`Scanner::semi_after`] from `c`.
    semis: RefCell<HashMap<(usize, usize), Option<usize>>>,
}

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    fn is_ident(&self, c: usize) -> bool {
        self.tok(c).class == TokenClass::Identifier
    }

    fn close_of(&self, c: usize) -> Option<usize> {
        self.closes[c]
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        self.tok(a).span.end == self.tok(b).span.start
    }

    /// Declarations in code positions `[lo, hi)`.
    fn body(&mut self, lo: usize, hi: usize, level: &Level) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        let mut c = lo;
        while c < hi {
            if matches!(self.text(c), ";" | "}") {
                c += 1;
                continue;
            }
            let Some((end, next)) = self.header_end(c, hi) else {
                c += 1;
                continue;
            };
            self.declaration(c, end, level, hi);
            c = next;
        }
        self.depth -= 1;
    }

    /// Where the declaration starting at `start` ends, and the position
    /// after it; `None` if the input is unbalanced or ends first.
    ///
    /// The scan depends only on the position and `hi`, so a failed scan
    /// records every position it passed and a later scan reaching one fails
    /// at once: resynchronizing one token later stays linear on long runs
    /// with no terminator.
    fn header_end(&self, start: usize, hi: usize) -> Option<(End, usize)> {
        let mut visited = Vec::new();
        let r = self.header_end_scan(start, hi, &mut visited);
        if r.is_none() {
            self.header_fails
                .borrow_mut()
                .extend(visited.into_iter().map(|c| (c, hi)));
        }
        r
    }

    /// Whether the token at `k` can end an operand (so a `{` after it in a
    /// constructor's initializer list opens the body).
    fn ends_operand(&self, k: usize) -> bool {
        let t = self.tok(k);
        matches!(t.class, TokenClass::Identifier | TokenClass::Literal)
            || matches!(t.text.as_str(), ")" | "]" | "}" | ">")
    }

    /// Whether the `{` at `c` in a constructor's initializer list opens
    /// the body: it follows an operand, and its closing `}` is not followed
    /// by `,`, `;`, `.`, `?`, `:`, `)`, `]` or an operator (a switch
    /// expression `switch (x) { ... },`, a closure or a map literal inside
    /// an initializer).
    fn init_body(&self, c: usize, hi: usize) -> bool {
        if !self.ends_operand(c - 1) {
            return false;
        }
        let Some(close) = self.close_of(c).filter(|&p| p < hi) else {
            return true;
        };
        if close + 1 >= hi {
            return true;
        }
        let after = self.tok(close + 1);
        !(matches!(after.text.as_str(), "," | ";" | "." | "?" | ":" | ")" | "]")
            || (after.class == TokenClass::Operator && after.text != "@"))
    }

    fn header_end_scan(
        &self,
        start: usize,
        hi: usize,
        visited: &mut Vec<usize>,
    ) -> Option<(End, usize)> {
        let mut c = start;
        // After `) :`, a constructor's initializer list: `=` assigns a
        // field, and a `{` after an operand opens the body.
        let mut init = false;
        // After `operator`, its name (`==`, `[]=`, `<`) runs to the `(`.
        let mut operator = false;
        while c < hi {
            if self.header_fails.borrow().contains(&(c, hi)) {
                return None;
            }
            visited.push(c);
            match self.text(c) {
                "(" | "[" => {
                    let paren = self.text(c) == "(";
                    c = self.close_of(c).filter(|&p| p < hi)? + 1;
                    if paren {
                        operator = false;
                        if c < hi && self.text(c) == ":" {
                            init = true;
                            c += 1;
                        }
                    }
                }
                "operator" if c + 1 < hi && !self.is_ident(c + 1) && self.text(c + 1) != "(" => {
                    operator = true;
                    c += 1;
                }
                "=" if !operator => {
                    if c + 1 < hi && self.text(c + 1) == ">" && self.adjacent(c, c + 1) {
                        let at = self.semi_after(c + 2, hi)?;
                        return Some((
                            End::Semi {
                                at,
                                head: c,
                                arrow: true,
                            },
                            at + 1,
                        ));
                    }
                    if init {
                        c += 1;
                        continue;
                    }
                    let at = self.semi_after(c, hi)?;
                    return Some((
                        End::Semi {
                            at,
                            head: c,
                            arrow: false,
                        },
                        at + 1,
                    ));
                }
                "{" if init && c > start && !self.init_body(c, hi) => {
                    c = self.close_of(c).filter(|&p| p < hi)? + 1;
                }
                "{" => {
                    return Some(match self.close_of(c).filter(|&p| p < hi) {
                        Some(close) => (End::Block { open: c, close }, close + 1),
                        // Unbalanced: the body runs to the end of the range.
                        None => (End::Block { open: c, close: hi }, hi),
                    });
                }
                ";" => {
                    return Some((
                        End::Semi {
                            at: c,
                            head: c,
                            arrow: false,
                        },
                        c + 1,
                    ))
                }
                "}" => return None,
                _ => c += 1,
            }
        }
        None
    }

    /// The `;` ending an expression starting at `c`, groups skipped.
    /// Memoized by position (every position the scan passes has the same
    /// answer), so repeated calls over one unterminated run stay linear.
    fn semi_after(&self, c: usize, hi: usize) -> Option<usize> {
        let mut visited = Vec::new();
        let r = self.semi_after_scan(c, hi, &mut visited);
        let mut memo = self.semis.borrow_mut();
        for v in visited {
            memo.insert((v, hi), r);
        }
        r
    }

    fn semi_after_scan(&self, mut c: usize, hi: usize, visited: &mut Vec<usize>) -> Option<usize> {
        while c < hi {
            if let Some(&r) = self.semis.borrow().get(&(c, hi)) {
                return r;
            }
            visited.push(c);
            match self.text(c) {
                "(" | "[" | "{" => c = self.close_of(c).filter(|&p| p < hi)? + 1,
                ";" => return Some(c),
                "}" => return None,
                _ => c += 1,
            }
        }
        None
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl {
            owner: None,
            name,
            kind,
            lang_kind: Some(lang.into()),
            span: span_between(&self.tok(first).span, &self.tok(last).span),
        });
    }

    /// Position after the annotations starting at `h` (`@override`,
    /// `@JsonKey(name: 'x')`, `@a.b.C()`), within `[h, lim)`.
    fn skip_annotations(&self, mut h: usize, lim: usize) -> Option<usize> {
        while h + 1 < lim && self.text(h) == "@" && self.is_ident(h + 1) {
            h += 2;
            while h + 1 < lim && self.text(h) == "." && self.is_ident(h + 1) {
                h += 2;
            }
            if h < lim && self.text(h) == "<" && self.adjacent(h - 1, h) {
                h = self.angle_end(h, lim)? + 1;
            }
            if h < lim && self.text(h) == "(" {
                h = self.close_of(h).filter(|&p| p < lim)? + 1;
            }
        }
        Some(h)
    }

    /// The `>` closing the `<` at `open` within `[open, lim)`, groups
    /// skipped.
    fn angle_end(&self, open: usize, lim: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut k = open;
        while k < lim {
            match self.text(k) {
                "<" => depth += 1,
                ">" => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                "(" | "[" | "{" => k = self.close_of(k).filter(|&p| p < lim)?,
                _ => {}
            }
            k += 1;
        }
        None
    }

    /// Record the declaration starting at `start`.
    fn declaration(&mut self, start: usize, end: End, level: &Level, hi: usize) {
        let (head_end, last) = match end {
            End::Block { open, close } => (open, close.min(hi - 1)),
            End::Semi { at, head, .. } => (head, at),
        };
        let Some(h) = self.skip_annotations(start, head_end) else {
            return;
        };
        if h >= head_end || DIRECTIVES.contains(&self.text(h)) {
            return;
        }
        if self.type_declaration(start, h, head_end, last, end) {
            return;
        }
        self.member(start, h, head_end, last, end, level);
    }

    /// A class, mixin, enum, extension or typedef whose first word after
    /// annotations is at `h`; false if it is none of those.
    fn type_declaration(
        &mut self,
        start: usize,
        h: usize,
        head_end: usize,
        last: usize,
        end: End,
    ) -> bool {
        let mut k = h;
        while k + 1 < head_end && CLASS_MODIFIERS.contains(&self.text(k)) {
            k += 1;
        }
        let at = |c: usize| if c < head_end { self.text(c) } else { "" };
        let (lang, n) = match at(k) {
            "mixin" if at(k + 1) == "class" => ("mixin class", k + 2),
            "mixin" if k + 1 < head_end && self.is_ident(k + 1) => ("mixin", k + 1),
            "class" => ("class", k + 1),
            "enum" => ("enum", k + 1),
            "extension" if at(k + 1) == "type" && k + 2 < head_end && self.is_ident(k + 2) => {
                let n = if at(k + 2) == "const" { k + 3 } else { k + 2 };
                ("extension type", n)
            }
            "extension" => ("extension", k + 1),
            "typedef" => {
                if let Some(n) = self.typedef_name(k + 1, head_end) {
                    let name = self.text(n).to_string();
                    self.push(name, SymbolKind::Type, "typedef", start, last);
                }
                return true;
            }
            _ => return false,
        };
        // `class const Point(...)`: a constant primary constructor.
        let n = if matches!(lang, "class" | "enum")
            && at(n) == "const"
            && n + 1 < head_end
            && self.is_ident(n + 1)
        {
            n + 1
        } else {
            n
        };
        let name = if lang == "extension" {
            self.extension_name(n, head_end)
        } else {
            (n < head_end && self.is_ident(n)).then_some(n)
        };
        let Some(name) = name else {
            return true;
        };
        let name_at = name;
        let name = self.text(name).to_string();
        self.push(name.clone(), SymbolKind::Type, lang, start, last);
        if lang == "extension type" {
            self.primary_fields(name_at + 1, head_end, true);
        } else if matches!(lang, "class" | "enum") {
            self.primary_fields(name_at + 1, head_end, false);
        }
        if let End::Block { open, close } = end {
            let level = Level::Type(name);
            if lang == "enum" {
                if let Some(semi) = self.enum_values(open + 1, close) {
                    self.body(semi + 1, close, &level);
                }
            } else {
                self.body(open + 1, close, &level);
            }
        }
        true
    }

    /// The fields a primary constructor declares in the header whose
    /// parameter list follows `k` (after the type's name): `value` in
    /// `extension type Id<T>._(int value)` (`all`: every parameter), `x`
    /// and `y` in `class Point(final int x, {var int y = 0})` (only `final`
    /// and `var` parameters). Each spans its parameter from its first token
    /// (annotations included) through its name.
    fn primary_fields(&mut self, mut k: usize, head_end: usize, all: bool) {
        if k < head_end && self.text(k) == "<" {
            match self.angle_end(k, head_end) {
                Some(x) => k = x + 1,
                None => return,
            }
        }
        if k + 1 < head_end && self.text(k) == "." && self.is_ident(k + 1) {
            k += 2;
        }
        if k >= head_end || self.text(k) != "(" {
            return;
        }
        let Some(close) = self.close_of(k).filter(|&x| x < head_end) else {
            return;
        };
        let mut seg = k + 1;
        let mut name = None;
        let mut declares = all;
        let mut default = false;
        // `<...>` type arguments: their commas do not end a parameter.
        let mut angle = 0usize;
        let mut p = k + 1;
        while p <= close {
            let t = if p < close { self.text(p) } else { ")" };
            // A parameter ends at a `,` or `)`, and at the bracket opening
            // or closing an optional or named section (`[...]`, `{...}`),
            // outside type arguments (a section bracket in a default value
            // ends it too, which reads the default's contents as no field).
            let section = matches!(t, "{" | "[" | "}" | "]");
            if p == close || (angle == 0 && (t == "," || section)) {
                if let Some(n) = name.filter(|_| declares) {
                    let text = self.text(n).to_string();
                    self.push(text, SymbolKind::Variable, "field", seg, n);
                }
                seg = p + 1;
                name = None;
                declares = all;
                default = false;
                p += 1;
                continue;
            }
            match t {
                // A function type's parameters, a record type, annotation
                // arguments or a bracket in a default value.
                "(" | "[" | "{" => {
                    p = self.close_of(p).filter(|&x| x < close).unwrap_or(close - 1);
                }
                // Before a default value only: a comma that splits a default
                // (`const <int, int>{}`, `a < b`) ends no declared name, since
                // the name comes before the `=`.
                "<" if !default => angle += 1,
                ">" if !(self.text(p - 1) == "=" && self.adjacent(p - 1, p)) => {
                    angle = angle.saturating_sub(1)
                }
                "=" if angle == 0 => default = true,
                "final" | "var" if !default => declares = true,
                _ if !default && self.is_ident(p) => name = Some(p),
                _ => {}
            }
            p += 1;
        }
    }
    /// The name of `extension Name<T> on T` (from `n`, after the keyword),
    /// or for an unnamed `extension <T> on List<T>` the type after `on`.
    fn extension_name(&self, n: usize, head_end: usize) -> Option<usize> {
        let mut k = n;
        if k < head_end && self.text(k) == "<" {
            k = self.angle_end(k, head_end)? + 1;
        }
        if k < head_end && self.is_ident(k) && self.text(k) != "on" {
            return Some(k);
        }
        (k + 1 < head_end && self.text(k) == "on" && self.is_ident(k + 1)).then_some(k + 1)
    }

    /// `typedef Name<T> = ...` or the older `typedef R Name<T>(...)`.
    fn typedef_name(&self, n: usize, head_end: usize) -> Option<usize> {
        if n + 1 < head_end && self.is_ident(n) && matches!(self.text(n + 1), "=" | "<") {
            return Some(n);
        }
        if n < head_end && self.is_ident(n) && n + 1 == head_end {
            return Some(n);
        }
        let mut last_ident = None;
        let mut angle = 0usize;
        let mut k = n;
        while k < head_end {
            match self.text(k) {
                "<" => angle += 1,
                ">" => angle = angle.saturating_sub(1),
                "(" if angle == 0 && k > n => {
                    if self.is_ident(k - 1) && self.text(k - 1) != "Function" {
                        return Some(k - 1);
                    }
                    if self.text(k - 1) == ">" {
                        return last_ident;
                    }
                    k = self.close_of(k).filter(|&p| p < head_end)?;
                }
                "(" | "[" => k = self.close_of(k).filter(|&p| p < head_end)?,
                _ if angle == 0 && self.is_ident(k) => last_ident = Some(k),
                _ => {}
            }
            k += 1;
        }
        None
    }

    /// A function, method, constructor, accessor, operator, field or
    /// variable whose words after annotations start at `h`.
    fn member(
        &mut self,
        start: usize,
        h: usize,
        head_end: usize,
        last: usize,
        end: End,
        level: &Level,
    ) {
        let mut m = h;
        let mut is_const = false;
        let mut modifiers = 0;
        while m < head_end && MEMBER_MODIFIERS.contains(&self.text(m)) && self.is_ident(m) {
            is_const |= self.text(m) == "const";
            modifiers += 1;
            m += 1;
        }
        if m >= head_end {
            return;
        }
        let mut factory = false;
        if let Level::Type(owner) = level {
            let at = |c: usize| if c < head_end { self.text(c) } else { "" };
            let word = |c: usize| c < head_end && self.is_ident(c);
            // The declaring-constructor shorthand of primary constructors
            // (Dart 3.13): `new(...)`, `new name(...)`, `factory(...)`,
            // `factory name(...)`, named by the class like the long forms
            // (`A`, `A.name`). An untyped `factory() {}` in a class reads as
            // the unnamed factory.
            let short = match at(m) {
                "new" if word(m) => Some((false, m + 1)),
                "factory" if word(m) => {
                    if word(m + 1) && (at(m + 1) == owner || at(m + 2) == ".") {
                        // The long form `factory A(...)`, `factory A.named(...)`.
                        factory = true;
                        m += 1;
                        None
                    } else {
                        Some((true, m + 1))
                    }
                }
                _ => None,
            };
            if let Some((is_factory, r)) = short {
                let named = word(r) && at(r + 1) == "(";
                if named || at(r) == "(" {
                    let mut name = owner.clone();
                    if named {
                        name.push('.');
                        name.push_str(self.text(r));
                    }
                    let lang = if is_factory { "factory" } else { "constructor" };
                    self.push(name, SymbolKind::Method, lang, start, last);
                    return;
                }
                // Otherwise `factory` is a name (`var factory = 1;`).
            }
        }
        let in_type = matches!(level, Level::Type(_));
        let callable = if in_type {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        let mut angle = 0usize;
        let mut last_ident = None;
        let mut name_end = head_end;
        let mut params = None;
        let mut k = m;
        while k < head_end {
            let t = self.text(k);
            if self.is_ident(k) && angle == 0 && k + 1 < head_end {
                // `bool operator ==(o)`, `T operator [](int i)`.
                if t == "operator"
                    && (self.tok(k + 1).class == TokenClass::Operator
                        || matches!(self.text(k + 1), "[" | "~"))
                {
                    let mut name = String::new();
                    let mut o = k + 1;
                    while o < head_end && self.text(o) != "(" {
                        name.push_str(self.text(o));
                        o += 1;
                    }
                    if !name.is_empty() {
                        self.push(name, callable, "operator", start, last);
                    }
                    return;
                }
                // `int get x`, `set x(int v)`.
                if matches!(t, "get" | "set") && self.is_ident(k + 1) {
                    let name = self.text(k + 1).to_string();
                    let lang = if t == "get" { "getter" } else { "setter" };
                    self.push(name, callable, lang, start, last);
                    return;
                }
            }
            match t {
                "<" => angle += 1,
                ">" => angle = angle.saturating_sub(1),
                "(" if angle == 0 => {
                    if k > m && self.is_ident(k - 1) && self.text(k - 1) != "Function" {
                        params = Some(k - 1);
                        break;
                    }
                    if k > m && self.text(k - 1) == ">" && last_ident.is_some() {
                        params = last_ident;
                        break;
                    }
                    // A record type or a function type's parameters.
                    match self.close_of(k).filter(|&p| p < head_end) {
                        Some(p) => k = p,
                        None => return,
                    }
                }
                "(" | "[" | "{" => match self.close_of(k).filter(|&p| p < head_end) {
                    Some(p) => k = p,
                    None => return,
                },
                "," if angle == 0 => {
                    name_end = k;
                    break;
                }
                _ if angle == 0 && self.is_ident(k) => last_ident = Some(k),
                _ => {}
            }
            k += 1;
        }
        if let Some(n) = params {
            let dotted = n >= m + 2 && self.text(n - 1) == "." && self.is_ident(n - 2);
            let base = if dotted { n - 2 } else { n };
            // A constructor is named by its class (a `factory` too: Dart
            // requires it), so the name decides.
            let ctor = match level {
                Level::Type(owner) => self.text(base) == owner,
                Level::File => false,
            };
            if ctor {
                let name: String = (base..=n).map(|c| self.text(c)).collect();
                let lang = if factory { "factory" } else { "constructor" };
                self.push(name, SymbolKind::Method, lang, start, last);
            } else {
                let lang = if in_type { "method" } else { "function" };
                self.push(self.text(n).to_string(), callable, lang, start, last);
            }
            return;
        }
        // A field or variable: `Type name = ...;`, `var name;`.
        if matches!(end, End::Block { .. } | End::Semi { arrow: true, .. }) {
            return;
        }
        // A statement starting with `,` has nothing before its name end.
        if name_end <= m {
            return;
        }
        let n = name_end - 1;
        if n < m
            || !self.is_ident(n)
            || (n == m && modifiers == 0)
            || KEYWORDS.contains(&self.text(n))
        {
            return;
        }
        let (kind, lang) = match (is_const, in_type) {
            (true, _) => (SymbolKind::Constant, "const"),
            (false, true) => (SymbolKind::Variable, "field"),
            (false, false) => (SymbolKind::Variable, "variable"),
        };
        self.push(self.text(n).to_string(), kind, lang, start, last);
    }

    /// Emit the values of an enum body in `[lo, hi)` and return the `;`
    /// ending the value list, if any. Values are comma-separated `@Ann
    /// name<T>.ctor(args)` entries before the first top-level `;`; each span
    /// runs from its first token through its last. An unbalanced bracket
    /// ends the scan (later values are dropped and members not scanned).
    fn enum_values(&mut self, mut c: usize, hi: usize) -> Option<usize> {
        while c < hi {
            let start = c;
            let mut name = None;
            while c < hi && !matches!(self.text(c), "," | ";") {
                match self.text(c) {
                    "@" if name.is_none() => {
                        let n = self.skip_annotations(c, hi)?;
                        c = if n == c { c + 1 } else { n };
                        continue;
                    }
                    "(" | "[" | "{" => {
                        c = self.close_of(c).filter(|&p| p < hi)? + 1;
                        continue;
                    }
                    _ if name.is_none() && self.is_ident(c) => name = Some(c),
                    _ => {}
                }
                c += 1;
            }
            if let Some(n) = name {
                let last = c.min(hi) - 1;
                self.push(
                    self.text(n).to_string(),
                    SymbolKind::Constant,
                    "enum value",
                    start,
                    last,
                );
            }
            if c < hi && self.text(c) == ";" {
                return Some(c);
            }
            c += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests;
