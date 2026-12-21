//! Swift extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer's default dialect, except strings
//! (with their `\(...)` interpolations and `#"..."#` delimiters), extended
//! regex literals, nesting block comments and backticked names, which
//! [`lex`] finds first so a quote or parenthesis inside an interpolation
//! never derails the scan. Declarations are found at file level and in
//! type, extension and protocol bodies:
//!
//! | Swift | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `class` / `struct` / `enum` / `protocol` / `actor` | Type | the keyword |
//! | `extension T` (named `T`, `A.B` for `extension A.B`) | Type | `extension` |
//! | `typealias` / `associatedtype` | Type | the keyword |
//! | `case a, b(Int)` in a body | Constant | `case` |
//! | `func` / `macro` in a type, extension or protocol | Method | `func` / `macro` |
//! | `func` / `macro` at file level | Function | `func` / `macro` |
//! | `init` / `deinit` / `subscript` | Method | the keyword |
//! | `var` / `let` (stored or computed) | Variable | the keyword |
//! | `infix operator <*>` / `precedencegroup P` | Other | `operator` / `precedencegroup` |
//!
//! An extension is a Type symbol named after the type it extends, and its
//! members nest in it, so `--grain class` rolls a member up to the
//! extension (which carries the type's name) whether or not the type is
//! declared in the same file. An initializer is named `init`, a
//! deinitializer `deinit`, a subscript `subscript`, an operator function by
//! its operator (`==`, `∪`); `class func` and `class var` are members, not
//! classes. Statements at file level (`guard`, `if`, `for`, `switch`,
//! ...) and scoped imports declare nothing.
//!
//! A declaration's span starts at its first attribute or modifier and runs
//! through the last token before a `;`, the enclosing closer, a line
//! starting with `#` (`#if`, `#else`, `#endif`), or the next line that
//! starts at or left of the declaration's first column outside brackets.
//! Until a type's or function's body opens, such a line that continues the
//! header (a `{`, or a line starting with `:`, `where`, `,`, `>`, `&`,
//! `->`, `throws`, `rethrows` or `async` or following one ending in `,`,
//! `:`, `&`, `<`, `->` or `where`) does not end it; nor, for a `typealias`
//! or `associatedtype`, does such a header line (other than `{`). Bodies of
//! functions, initializers, accessors and closures are not scanned (no
//! local declarations). Declarations inside `#if` blocks are found as if
//! the directives were not there. Bodies nested more than [`MAX_DEPTH`]
//! deep are not scanned (the outer declarations are kept). Unbalanced
//! brackets do not set `has_errors` (the scanner resynchronizes); an
//! unterminated string, interpolation, comment or backticked name does,
//! and the file then gets tokens only.
//!
//! Known limits: `var a = 1, b = 2` yields `a` only and tuple patterns
//! (`let (a, b) = p`) are not symbols; a bare regex literal (`/a"b/`) is
//! lexed as code, so a quote in it reads as an unterminated string; a
//! declaration (other than a header continued as above) whose continuation
//! lines start at or left of its first column ends early.
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use std::cell::RefCell;
use std::collections::HashMap;

pub mod lex;

pub struct SwiftExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself.
pub const SWIFT_TOKENIZER: TokenizerOptions = TokenizerOptions::DEFAULT;

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "class",
    "struct",
    "enum",
    "protocol",
    "actor",
    "extension",
    "typealias",
    "associatedtype",
    "case",
    "func",
    "macro",
    "init",
    "deinit",
    "subscript",
    "var",
    "let",
    "operator",
    "precedencegroup",
];

/// Swift's reserved words (declarations, statements, expressions and
/// types). Contextual keywords (`open`, `mutating`, `some`, `async`,
/// `actor`, `get`, `set`, ...) stay identifiers. A backticked name is one
/// token, so it never matches; neither does a member name after `.`.
const KEYWORDS: &[&str] = &[
    "Any",
    "Self",
    "as",
    "associatedtype",
    "break",
    "case",
    "catch",
    "class",
    "continue",
    "default",
    "defer",
    "deinit",
    "do",
    "else",
    "enum",
    "extension",
    "fallthrough",
    "false",
    "fileprivate",
    "for",
    "func",
    "guard",
    "if",
    "import",
    "in",
    "init",
    "inout",
    "internal",
    "is",
    "let",
    "nil",
    "operator",
    "precedencegroup",
    "private",
    "protocol",
    "public",
    "repeat",
    "rethrows",
    "return",
    "self",
    "static",
    "struct",
    "subscript",
    "super",
    "switch",
    "throw",
    "throws",
    "true",
    "try",
    "typealias",
    "var",
    "where",
    "while",
];

impl Extractor for SwiftExtractor {
    fn language(&self) -> &str {
        "swift"
    }

    fn extensions(&self) -> &[&str] {
        &["swift"]
    }

    fn version(&self) -> String {
        format!("swift-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        // A keyword right after `.` is a member name (`.default`, `x.init`).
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

/// Symbols in Swift tokens (as produced by [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let mut s = Scanner {
        tokens,
        code: &code,
        closes: code_close_table(tokens, &code),
        out: Vec::new(),
        depth: 0,
        modifier_walks: RefCell::default(),
    };
    s.body(0, code.len(), Ctx::File);
    s.out
}

const MODIFIERS: &[&str] = &[
    "public",
    "private",
    "fileprivate",
    "internal",
    "open",
    "package",
    "static",
    "final",
    "override",
    "mutating",
    "nonmutating",
    "lazy",
    "weak",
    "unowned",
    "required",
    "convenience",
    "optional",
    "dynamic",
    "indirect",
    "prefix",
    "postfix",
    "infix",
    "nonisolated",
    "isolated",
    "distributed",
    "consuming",
    "borrowing",
    "__consuming",
];

const DECL_KEYWORDS: &[&str] = &[
    "class",
    "struct",
    "enum",
    "protocol",
    "actor",
    "extension",
    "func",
    "init",
    "deinit",
    "subscript",
    "var",
    "let",
    "typealias",
    "associatedtype",
    "case",
    "operator",
    "precedencegroup",
    "macro",
];

/// Statement keywords that start no declaration at file level.
const STATEMENTS: &[&str] = &[
    "guard", "if", "while", "for", "switch", "repeat", "do", "defer",
];

/// Nesting depth past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

/// What encloses a body.
#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    /// File: `func` is a Function, `case` is not a declaration.
    File,
    /// Type, extension or protocol: `func` is a Method.
    Type,
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    /// [`code_close_table`] of `code`: closers found in one linear pass.
    closes: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    depth: usize,
    /// `(c, hi)` -> [`Scanner::keyword_after_modifiers`] from `c`.
    modifier_walks: RefCell<HashMap<(usize, usize), Option<usize>>>,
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

    fn new_line(&self, c: usize) -> bool {
        c > 0 && self.tok(c).span.start_line > self.tok(c - 1).span.end_line
    }

    /// The name a token stands for: a backticked name without its
    /// backticks and the whitespace inside them (`` `a b ` `` is `a b`).
    fn name(&self, c: usize) -> String {
        let t = self.text(c);
        match t.strip_prefix('`').and_then(|t| t.strip_suffix('`')) {
            Some(inner) if !inner.trim().is_empty() => inner.trim().to_string(),
            _ => t.to_string(),
        }
    }

    /// Declarations in code positions `[lo, hi)`.
    fn body(&mut self, lo: usize, hi: usize, ctx: Ctx) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, ctx);
        self.depth -= 1;
    }

    fn body_inner(&mut self, lo: usize, hi: usize, ctx: Ctx) {
        let mut c = lo;
        while c < hi {
            // `x.init`, `.default`: a member, not a declaration.
            if c > lo && self.text(c - 1) == "." && self.adjacent(c - 1, c) {
                c += 1;
                continue;
            }
            // Statements in a script or `main.swift` (`guard let x = y
            // else { ... }`, `if`, `for`, ...) declare nothing.
            if ctx == Ctx::File
                && STATEMENTS.contains(&self.text(c))
                && self.is_ident(c)
                && !(c > lo && self.text(c - 1) == "#" && self.adjacent(c - 1, c))
            {
                c = self.statement_end(c, hi);
                continue;
            }
            // `import struct M.T`, `@testable import M`: not declarations.
            if self.text(c) == "import" {
                c += 1;
                while c < hi && !self.new_line(c) && self.text(c) != ";" {
                    c += 1;
                }
                continue;
            }
            if let Some(kw) = self.keyword_after_modifiers(c, hi) {
                if ctx == Ctx::Type || self.text(kw) != "case" {
                    c = self.declaration(c, kw, hi, ctx) + 1;
                    continue;
                }
            }
            c = match self.text(c) {
                "(" | "[" | "{" => match self.close_of(c) {
                    Some(x) if x < hi => x + 1,
                    _ => c + 1,
                },
                _ => c + 1,
            };
        }
    }

    /// If attributes and modifiers starting at `c` lead to a declaration
    /// keyword, its position.
    ///
    /// The walk depends only on the position, so every position it passes
    /// gets the same answer; remembering them keeps a long run of modifiers
    /// linear instead of one walk per token.
    fn keyword_after_modifiers(&self, c: usize, hi: usize) -> Option<usize> {
        let mut visited = Vec::new();
        let r = self.modifier_walk(c, hi, &mut visited);
        let mut memo = self.modifier_walks.borrow_mut();
        for v in visited {
            memo.insert((v, hi), r);
        }
        r
    }

    fn modifier_walk(&self, c: usize, hi: usize, visited: &mut Vec<usize>) -> Option<usize> {
        let mut k = c;
        while k < hi {
            if let Some(&r) = self.modifier_walks.borrow().get(&(k, hi)) {
                return r;
            }
            visited.push(k);
            let t = self.text(k);
            if DECL_KEYWORDS.contains(&t) && self.is_ident(k) && !self.class_modifier(k, hi) {
                // `actor` and `macro` are contextual: a declaration only
                // when a name follows.
                if matches!(t, "actor" | "macro") && !(k + 1 < hi && self.is_ident(k + 1)) {
                    return None;
                }
                return Some(k);
            }
            k = self.after_modifier(k, hi)?;
        }
        None
    }

    /// The position after the statement whose keyword is at `c`: its
    /// condition and every `{ ... }` block chained by `else` or `catch`,
    /// or the next line at or left of its column when it has no block
    /// (`repeat { } while x`, `defer`).
    fn statement_end(&self, c: usize, hi: usize) -> usize {
        let col = self.tok(c).span.start_col;
        let mut k = c + 1;
        while k < hi {
            let t = self.text(k);
            if self.new_line(k) && self.tok(k).span.start_col <= col && t != "{" {
                return k;
            }
            match t {
                "{" => {
                    k = self.close_of(k).filter(|&x| x < hi).map_or(hi, |x| x + 1);
                    if k < hi && matches!(self.text(k), "else" | "catch") {
                        continue;
                    }
                    return k;
                }
                "(" | "[" => {
                    k = self
                        .close_of(k)
                        .filter(|&x| x < hi)
                        .map_or(k + 1, |x| x + 1)
                }
                ";" | "}" => return k,
                _ => k += 1,
            }
        }
        hi
    }

    /// Whether the `class` at `k` is a modifier (`class func`, `class
    /// override var`).
    fn class_modifier(&self, k: usize, hi: usize) -> bool {
        self.text(k) == "class"
            && k + 1 < hi
            && (matches!(self.text(k + 1), "func" | "var" | "let" | "subscript")
                || MODIFIERS.contains(&self.text(k + 1)))
    }

    /// Position after the attribute or modifier at `k`, if it is one.
    fn after_modifier(&self, k: usize, hi: usize) -> Option<usize> {
        let t = self.text(k);
        let more = |n: usize| n < hi && (self.is_ident(n) || self.text(n) == "@");
        if (MODIFIERS.contains(&t) || self.class_modifier(k, hi)) && self.is_ident(k) {
            // `private(set)`, `unowned(safe)`, `nonisolated(unsafe)`.
            let mut n = k + 1;
            if n < hi && self.text(n) == "(" && self.adjacent(k, n) {
                n = self.close_of(n).filter(|&x| x < hi)? + 1;
            }
            return more(n).then_some(n);
        }
        if t != "@" || k + 1 >= hi || !self.is_ident(k + 1) || !self.adjacent(k, k + 1) {
            return None;
        }
        // `@MainActor`, `@Module.Wrapper`, `@available(iOS 15, *)`.
        let mut k = k + 2;
        while k + 1 < hi && self.text(k) == "." && self.is_ident(k + 1) && self.adjacent(k - 1, k) {
            k += 2;
        }
        if k < hi && self.text(k) == "(" && self.adjacent(k - 1, k) {
            k = self.close_of(k).filter(|&x| x < hi)? + 1;
        }
        Some(k)
    }

    /// Last code position of the declaration whose first token is `start`
    /// and keyword `kw`, within `[start, hi)`.
    fn decl_end(&self, start: usize, kw: usize, hi: usize) -> usize {
        let col = self.tok(start).span.start_col;
        let block = matches!(
            self.text(kw),
            "class"
                | "struct"
                | "enum"
                | "protocol"
                | "actor"
                | "extension"
                | "func"
                | "init"
                | "deinit"
                | "subscript"
        );
        // A type alias or associated type continues on header lines too
        // (`typealias A<\nT\n> = B`, `associatedtype X\n: P`).
        let alias = matches!(self.text(kw), "typealias" | "associatedtype");
        let mut depth = 0usize;
        let mut last = kw;
        // A `{` or `=` was seen outside brackets; the first `{` before any
        // `=` opens the body, and the declaration ends where it closes.
        let mut opened = false;
        let mut body = false;
        for k in kw + 1..hi {
            let t = self.text(k);
            if depth == 0 {
                if t == ";" || (t == "#" && self.new_line(k)) {
                    break;
                }
                if self.new_line(k)
                    && self.tok(k).span.start_col <= col
                    && !(block && !opened && (t == "{" || self.continues_header(k, hi)))
                    && !(alias && self.continues_header(k, hi))
                {
                    break;
                }
                // An assignment `=`, not part of `==`, `!=`, `<=` or `>=`
                // (`where Failure == Never`).
                let assign = t == "="
                    && !(self.adjacent(k - 1, k)
                        && matches!(self.text(k - 1), "=" | "!" | "<" | ">"))
                    && !(k + 1 < hi && self.adjacent(k, k + 1) && self.text(k + 1) == "=");
                if t == "{" || assign {
                    body = block && t == "{" && !opened;
                    opened = true;
                }
            }
            match t {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    if depth == 0 && body && t == "}" {
                        return k;
                    }
                }
                _ => {}
            }
            last = k;
        }
        last
    }

    /// Whether the line starting at `k` continues the header of a type or
    /// function whose body has not opened yet: it starts with `:`,
    /// `where`, `,`, `>`, `&`, `->`, `throws`, `rethrows` or `async`, or the
    /// line before ends with `,`, `:`, `&`, `<`, `->` or `where`. Any other
    /// line ends the declaration, so a protocol requirement or a type
    /// without a body never swallows the next declaration.
    fn continues_header(&self, k: usize, hi: usize) -> bool {
        let arrow = |a: usize| {
            a > 0 && self.text(a) == ">" && self.text(a - 1) == "-" && self.adjacent(a - 1, a)
        };
        if matches!(self.text(k - 1), "," | ":" | "&" | "<" | "where") || arrow(k - 1) {
            return true;
        }
        matches!(
            self.text(k),
            ":" | "where" | "," | ">" | "&" | "throws" | "rethrows" | "async"
        ) || (self.text(k) == "-" && k + 1 < hi && arrow(k + 1))
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl {
            name,
            kind,
            lang_kind: Some(lang.to_string()),
            span: span_between(&self.tok(first).span, &self.tok(last).span),
            owner: None,
        });
    }

    /// An operator name from `k`: adjacent operator characters and dots
    /// (`==`, `..<`, `<*>`), Unicode operator characters included (`∪`,
    /// `√`, which the tokenizer gives as punctuation).
    fn operator_name(&self, k: usize, end: usize) -> Option<String> {
        let op = |c: usize| {
            let t = self.tok(c);
            match t.class {
                TokenClass::Operator => true,
                TokenClass::Punctuation => !matches!(
                    t.text.as_str(),
                    "(" | ")" | "[" | "]" | "{" | "}" | ":" | ";" | "," | "#" | "`" | "\\"
                ),
                _ => false,
            }
        };
        if k > end || !op(k) {
            return None;
        }
        let mut name = self.text(k).to_string();
        let mut c = k + 1;
        while c <= end && op(c) && self.adjacent(c - 1, c) {
            name.push_str(self.text(c));
            c += 1;
        }
        Some(name)
    }

    /// Record the declaration starting at `start` with keyword `kw`; returns
    /// its last code position.
    fn declaration(&mut self, start: usize, kw: usize, hi: usize, ctx: Ctx) -> usize {
        let end = self.decl_end(start, kw, hi);
        let n = kw + 1;
        let ident = n <= end && self.is_ident(n);
        let kw_text = self.text(kw).to_string();
        let member = if ctx == Ctx::Type {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        let (name, kind, body) = match kw_text.as_str() {
            "class" | "struct" | "enum" | "protocol" | "actor" if ident => {
                (self.name(n), SymbolKind::Type, true)
            }
            "extension" if ident => {
                let mut name = self.name(n);
                let mut k = n + 1;
                while k < end && self.text(k) == "." && self.is_ident(k + 1) {
                    name.push('.');
                    name.push_str(&self.name(k + 1));
                    k += 2;
                }
                (name, SymbolKind::Type, true)
            }
            "typealias" | "associatedtype" if ident => (self.name(n), SymbolKind::Type, false),
            "precedencegroup" if ident => (self.name(n), SymbolKind::Other, false),
            "operator" => match self.operator_name(n, end) {
                Some(op) => (op, SymbolKind::Other, false),
                None => return end,
            },
            "func" if ident => (self.name(n), member, false),
            "func" => match self.operator_name(n, end) {
                Some(op) => (op, member, false),
                None => return end,
            },
            "macro" if ident => (self.name(n), member, false),
            "init" | "deinit" | "subscript" => (kw_text.clone(), SymbolKind::Method, false),
            "var" | "let" if ident => (self.name(n), SymbolKind::Variable, false),
            "case" => {
                self.enum_case(start, kw, end);
                return end;
            }
            _ => return end,
        };
        self.push(name, kind, &kw_text, start, end);
        if body {
            if let Some((lo, close)) = self.type_body(n + 1, end) {
                self.body(lo, close, Ctx::Type);
            }
        }
        end
    }

    /// `case a, b(Int), c = 1` with its keyword at `kw`: one constant per
    /// element, the first spanning from `start`.
    fn enum_case(&mut self, start: usize, kw: usize, end: usize) {
        let mut k = kw + 1;
        let mut first = start;
        while k <= end && self.is_ident(k) {
            let n = k;
            let mut e = k + 1;
            while e <= end && self.text(e) != "," {
                if matches!(self.text(e), "(" | "[" | "{") {
                    match self.close_of(e).filter(|&x| x <= end) {
                        Some(x) => e = x,
                        None => {
                            e = end + 1;
                            break;
                        }
                    }
                }
                e += 1;
            }
            let last = e.min(end + 1) - 1;
            let single = first == start && e > end;
            let first_pos = if single { start } else { first };
            self.push(self.name(n), SymbolKind::Constant, "case", first_pos, last);
            if e > end {
                return;
            }
            k = e + 1;
            first = k;
        }
    }

    /// The `{ ... }` body of a type whose header continues at `k`:
    /// `(lo, close)` code positions, `close` exclusive.
    fn type_body(&self, mut k: usize, end: usize) -> Option<(usize, usize)> {
        while k <= end {
            match self.text(k) {
                "{" => {
                    let close = self.close_of(k).filter(|&x| x <= end).unwrap_or(end + 1);
                    return Some((k + 1, close));
                }
                "(" | "[" => k = self.close_of(k).filter(|&x| x <= end)? + 1,
                _ => k += 1,
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
