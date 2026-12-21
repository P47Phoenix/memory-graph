//! Kotlin extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer's default dialect, except strings
//! (with their `${...}` templates), nesting block comments, char literals
//! and backticked names, which [`lex`] finds first so a quote or brace
//! inside a template never derails the scan. Declarations are found at file
//! level and in class, interface and object bodies:
//!
//! | Kotlin | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `package a.b` (to the end of the file) | Module | `package` |
//! | `class`, with its form | Type | `class` / `data class` / `enum class` / `sealed class` / `annotation class` / `value class` / `inner class` |
//! | `interface` | Type | `interface` / `sealed interface` / `fun interface` |
//! | `object` | Type | `object` / `data object` / `companion object` |
//! | `typealias` | Type | `typealias` |
//! | an enum entry | Constant | `enum entry` |
//! | `fun` in a class, interface or object, or with a receiver | Method | `fun` |
//! | `fun` at file level | Function | `fun` |
//! | a secondary `constructor` | Method | `constructor` |
//! | `val` / `var` (also `val`/`var` parameters of a primary constructor) | Variable | `val` / `var` |
//! | `const val` | Constant | `const val` |
//!
//! An extension function or property (`fun Rect.area()`, `val
//! String.size`) is named by itself (`area`) and carries the receiver's
//! type name (`Rect`; `Bar` for `Foo.Bar<T>`, `String` for `String?`) as its
//! owner hint, so `--grain class` rolls it up under that type when the type
//! is declared in the same file or package directory (no owner when the
//! receiver is the function's own type parameter, `fun <T> T.f()`). A companion object
//! without a name is named `Companion`; a constructor is named by its
//! class.
//!
//! A declaration's span starts at its first annotation or modifier and runs
//! through the last token before a `;`, the enclosing closer, or the next
//! line that starts at or left of the declaration's first column outside
//! brackets. Until a class's or function's body opens, such a line that
//! continues the header (a `{`, `constructor` with its modifiers, or a line
//! starting with `:`, `where`, `,`, `>` or `->` or following one ending in
//! `,`, `:`, `&`, `->` or `where`) does not end it.
//! Bodies of functions, properties, `init` blocks and enum entries are not
//! scanned (no local declarations, no lambdas or object expressions).
//! Bodies nested more than [`MAX_DEPTH`] deep are not scanned (the outer
//! declarations are kept). Unbalanced brackets do not set `has_errors` (the
//! scanner resynchronizes); an unterminated string, template, comment, char
//! literal or backticked name does, and the file then gets tokens only.
//!
//! Known limits: destructuring declarations (`val (a, b) = p`) are not
//! symbols; `init` blocks, anonymous objects and lambdas are skipped; the
//! primary constructor itself is not a symbol (its `val`/`var` parameters
//! are); a declaration (other than a header continued as above) whose
//! continuation lines start at or left of its first column ends early.
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use std::cell::RefCell;
use std::collections::HashMap;

pub mod lex;

pub struct KotlinExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself.
pub const KOTLIN_TOKENIZER: TokenizerOptions = TokenizerOptions::DEFAULT;

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "package",
    "class",
    "data class",
    "enum class",
    "sealed class",
    "annotation class",
    "value class",
    "inner class",
    "interface",
    "sealed interface",
    "fun interface",
    "object",
    "data object",
    "companion object",
    "typealias",
    "enum entry",
    "fun",
    "constructor",
    "val",
    "var",
    "const val",
];

/// Kotlin's hard keywords. Soft and modifier keywords (`data`, `open`,
/// `by`, `get`, `constructor`, `init`, ...) can be names and stay
/// identifiers. A backticked name is one token, so it never matches.
const KEYWORDS: &[&str] = &[
    "as",
    "break",
    "class",
    "continue",
    "do",
    "else",
    "false",
    "for",
    "fun",
    "if",
    "in",
    "interface",
    "is",
    "null",
    "object",
    "package",
    "return",
    "super",
    "this",
    "throw",
    "true",
    "try",
    "typealias",
    "typeof",
    "val",
    "var",
    "when",
    "while",
];

impl Extractor for KotlinExtractor {
    fn language(&self) -> &str {
        "kotlin"
    }

    fn extensions(&self) -> &[&str] {
        &["kt", "kts"]
    }

    fn version(&self) -> String {
        format!("kotlin-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        // A keyword right after `.` or `::` is a member name (`x.in`).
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

/// Symbols in Kotlin tokens (as produced by [`lex::tokenize`]).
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
    s.body(0, code.len(), &Ctx::File);
    s.out
}

const MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "internal",
    "open",
    "final",
    "abstract",
    "sealed",
    "data",
    "enum",
    "annotation",
    "inner",
    "value",
    "inline",
    "noinline",
    "crossinline",
    "override",
    "lateinit",
    "const",
    "external",
    "tailrec",
    "operator",
    "infix",
    "suspend",
    "vararg",
    "reified",
    "expect",
    "actual",
    "companion",
];

const DECL_KEYWORDS: &[&str] = &[
    "package",
    "class",
    "interface",
    "object",
    "fun",
    "val",
    "var",
    "typealias",
    "constructor",
];

/// Nesting depth past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

/// What encloses a body.
enum Ctx {
    /// File (or package): `fun` is a Function unless it has a receiver.
    File,
    /// Class, interface or object named `.0`: `fun` is a Method, and
    /// `constructor` is one named `.0`.
    Type(String),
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
    fn body(&mut self, lo: usize, hi: usize, ctx: &Ctx) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, ctx);
        self.depth -= 1;
    }

    fn body_inner(&mut self, lo: usize, hi: usize, ctx: &Ctx) {
        let mut c = lo;
        while c < hi {
            // `x.class`, `Foo::class`: a member, not a declaration.
            if c > lo && matches!(self.text(c - 1), "." | ":") && self.adjacent(c - 1, c) {
                c += 1;
                continue;
            }
            if let Some(kw) = self.keyword_after_modifiers(c, hi) {
                c = self.declaration(c, kw, hi, ctx) + 1;
                continue;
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

    /// If annotations and modifiers starting at `c` lead to a declaration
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
            if DECL_KEYWORDS.contains(&t) {
                return Some(k);
            }
            k = self.after_modifier(k, hi)?;
        }
        None
    }

    /// Position after the annotation or modifier at `k`, if it is one.
    fn after_modifier(&self, k: usize, hi: usize) -> Option<usize> {
        let t = self.text(k);
        let more = |n: usize| n < hi && (self.is_ident(n) || self.text(n) == "@");
        if MODIFIERS.contains(&t) && self.is_ident(k) && more(k + 1) {
            return Some(k + 1);
        }
        // Context receivers and parameters: `context(Foo, bar: Bar)`.
        if t == "context" && k + 1 < hi && self.text(k + 1) == "(" {
            let close = self.close_of(k + 1).filter(|&x| x + 1 < hi)?;
            return more(close + 1).then_some(close + 1);
        }
        if t != "@" || k + 1 >= hi {
            return None;
        }
        let mut k = k + 1;
        // `@[A B(1)]`
        if self.text(k) == "[" {
            return self.close_of(k).filter(|&x| x < hi).map(|x| x + 1);
        }
        if !self.is_ident(k) {
            return None;
        }
        k += 1;
        // A use-site target: `@get:Rule`, `@field:[A]`. A file annotation
        // (`@file:JvmName`) belongs to no declaration.
        if k + 1 < hi && self.text(k) == ":" && self.adjacent(k - 1, k) {
            if self.text(k - 1) == "file" {
                return None;
            }
            if self.text(k + 1) == "[" {
                return self.close_of(k + 1).filter(|&x| x < hi).map(|x| x + 1);
            }
            if !self.is_ident(k + 1) {
                return None;
            }
            k += 2;
        }
        while k + 1 < hi && self.text(k) == "." && self.is_ident(k + 1) {
            k += 2;
        }
        // Type arguments and arguments: `@Ann<T>`, `@Ann("x")`.
        if k < hi && self.text(k) == "<" && self.adjacent(k - 1, k) {
            k = self.angle_end(k, hi)? + 1;
        }
        if k < hi && self.text(k) == "(" && self.adjacent(k - 1, k) {
            k = self.close_of(k).filter(|&x| x < hi)? + 1;
        }
        Some(k)
    }

    /// The `>` closing the `<` at `open`, within `[open, hi)`: angle
    /// brackets counted, groups skipped, `->` not a closer. Gives up at a
    /// `{`, `=` or `;` outside groups.
    fn angle_end(&self, open: usize, hi: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut k = open;
        while k < hi {
            match self.text(k) {
                "<" => depth += 1,
                ">" if !(k > 0 && self.text(k - 1) == "-" && self.adjacent(k - 1, k)) => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                "(" | "[" => {
                    k = self.close_of(k).filter(|&x| x < hi)?;
                }
                "{" | "}" | "=" | ";" | ")" | "]" => return None,
                _ => {}
            }
            k += 1;
        }
        None
    }

    /// Last code position of the declaration whose first token is `start`
    /// and keyword `kw`, within `[start, hi)`.
    fn decl_end(&self, start: usize, kw: usize, hi: usize) -> usize {
        let col = self.tok(start).span.start_col;
        let block = matches!(
            self.text(kw),
            "class" | "interface" | "object" | "fun" | "constructor"
        );
        let mut depth = 0usize;
        let mut last = kw;
        // A `{` or `=` was seen outside brackets; the first `{` before any
        // `=` opens the body, and the declaration ends where it closes.
        let mut opened = false;
        let mut body = false;
        for k in kw + 1..hi {
            let t = self.text(k);
            if depth == 0 {
                if t == ";" {
                    break;
                }
                if self.new_line(k)
                    && self.tok(k).span.start_col <= col
                    && !(block && !opened && (t == "{" || self.continues_header(kw, k, hi)))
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

    /// Whether the line starting at `k` continues the header of a class or
    /// function whose body has not opened yet: it starts with `:`,
    /// `where`, `,`, `>` or `->`, the line before ends with `,`, `:`, `&`,
    /// `->` or `where`, or it is a primary constructor (`@Inject internal
    /// constructor(`) after a `class` header. Any other line ends the declaration, so a class or
    /// function without a body never swallows the next one.
    fn continues_header(&self, kw: usize, k: usize, hi: usize) -> bool {
        let arrow = |a: usize| {
            a > 0 && self.text(a) == ">" && self.text(a - 1) == "-" && self.adjacent(a - 1, a)
        };
        if matches!(self.text(k - 1), "," | ":" | "&" | "where") || arrow(k - 1) {
            return true;
        }
        if matches!(self.text(k), ":" | "where" | "," | ">")
            || (self.text(k) == "-" && k + 1 < hi && arrow(k + 1))
        {
            return true;
        }
        // Only a class has a primary constructor: after a function or a
        // secondary constructor, a `constructor` line is the next one.
        if self.text(kw) != "class" {
            return false;
        }
        let mut j = k;
        while j < hi {
            if self.text(j) == "constructor" {
                return true;
            }
            match self.after_modifier(j, hi) {
                Some(n) if n > j => j = n,
                _ => return false,
            }
        }
        false
    }

    fn push(&mut self, sym: Sym, first: usize, last: usize) {
        self.out.push(SymbolDecl {
            name: sym.name,
            kind: sym.kind,
            lang_kind: Some(sym.lang.to_string()),
            span: span_between(&self.tok(first).span, &self.tok(last).span),
            owner: sym.owner,
        });
    }

    /// The modifiers (not annotations) in `[start, kw)`.
    fn modifiers(&self, start: usize, kw: usize) -> Vec<&str> {
        let mut out = Vec::new();
        let mut k = start;
        while k < kw {
            if self.text(k) == "@" || self.text(k) == "context" {
                match self.after_modifier(k, kw + 1) {
                    Some(n) if n > k => k = n,
                    _ => k += 1,
                }
                continue;
            }
            out.push(self.text(k));
            k += 1;
        }
        out
    }

    /// Record the declaration starting at `start` with keyword `kw`; returns
    /// its last code position.
    fn declaration(&mut self, start: usize, kw: usize, hi: usize, ctx: &Ctx) -> usize {
        if self.text(kw) == "package" {
            if matches!(ctx, Ctx::File) {
                return self.package(start, kw, hi);
            }
            return kw;
        }
        let end = self.decl_end(start, kw, hi);
        let mods = self.modifiers(start, kw);
        let has = |m: &str| mods.contains(&m);
        let n = kw + 1;
        let lang = match self.text(kw) {
            "fun" if n <= end && self.text(n) == "interface" => {
                return self.type_decl(start, n, end, "fun interface");
            }
            "class" => match () {
                _ if has("enum") => "enum class",
                _ if has("annotation") => "annotation class",
                _ if has("data") => "data class",
                _ if has("sealed") => "sealed class",
                _ if has("value") || has("inline") => "value class",
                _ if has("inner") => "inner class",
                _ => "class",
            },
            "interface" if has("sealed") => "sealed interface",
            "interface" => "interface",
            "object" if has("companion") => "companion object",
            "object" if has("data") => "data object",
            "object" => "object",
            "typealias" => {
                if n <= end && self.is_ident(n) {
                    let name = self.name(n);
                    self.push(Sym::new(name, SymbolKind::Type, "typealias"), start, end);
                }
                return end;
            }
            "fun" => {
                if let Some((name, owner, receiver)) = self.callable_name(n, end) {
                    let kind = if matches!(ctx, Ctx::Type(_)) || receiver {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    let mut sym = Sym::new(name, kind, "fun");
                    sym.owner = owner;
                    self.push(sym, start, end);
                }
                return end;
            }
            "val" | "var" => {
                let is_const = has("const");
                if let Some((name, owner)) = self.property_name(n, end) {
                    let mut sym = if is_const {
                        Sym::new(name, SymbolKind::Constant, "const val")
                    } else {
                        let lang = if self.text(kw) == "val" { "val" } else { "var" };
                        Sym::new(name, SymbolKind::Variable, lang)
                    };
                    sym.owner = owner;
                    self.push(sym, start, end);
                }
                return end;
            }
            "constructor" => {
                if let Ctx::Type(owner) = ctx {
                    if n <= end && self.text(n) == "(" {
                        let sym = Sym::new(owner.clone(), SymbolKind::Method, "constructor");
                        self.push(sym, start, end);
                    }
                }
                return end;
            }
            _ => return end,
        };
        self.type_decl(start, kw, end, lang)
    }

    /// A class, interface or object whose keyword is at `kw`.
    fn type_decl(&mut self, start: usize, kw: usize, end: usize, lang: &'static str) -> usize {
        let n = kw + 1;
        let named = n <= end && self.is_ident(n) && !self.new_line(n);
        let name = if named {
            self.name(n)
        } else if lang == "companion object" {
            "Companion".to_string()
        } else {
            // An object expression or a stray keyword.
            return end;
        };
        self.push(Sym::new(name.clone(), SymbolKind::Type, lang), start, end);
        let mut k = if named { n + 1 } else { n };
        if lang.ends_with("class") {
            k = self.primary_constructor(k, end);
        }
        let Some((lo, close)) = self.class_body(k, end) else {
            return end;
        };
        let ctx = Ctx::Type(name);
        if lang == "enum class" {
            let members = self.enum_entries(lo, close);
            self.body(members, close, &ctx);
        } else {
            self.body(lo, close, &ctx);
        }
        end
    }

    /// The `val`/`var` parameters of a primary constructor in the class
    /// header from `k` (`<T> @Inject constructor(val a: A)`); returns the
    /// position after it.
    fn primary_constructor(&mut self, mut k: usize, end: usize) -> usize {
        if k <= end && self.text(k) == "<" {
            match self.angle_end(k, end + 1) {
                Some(x) => k = x + 1,
                None => return k,
            }
        }
        while k <= end && self.text(k) != "(" {
            match self.after_modifier(k, end + 1) {
                Some(n) => k = n,
                None if self.text(k) == "constructor" => k += 1,
                None => return k,
            }
        }
        if k > end {
            return k;
        }
        let Some(close) = self.close_of(k).filter(|&x| x <= end) else {
            return k;
        };
        let mut p = k + 1;
        while p < close {
            let seg_end = self.parameter_end(p, close);
            if let Some(kw) = self.keyword_after_modifiers(p, seg_end) {
                let t = self.text(kw);
                if matches!(t, "val" | "var") && kw + 1 < seg_end && self.is_ident(kw + 1) {
                    let lang = if t == "val" { "val" } else { "var" };
                    let sym = Sym::new(self.name(kw + 1), SymbolKind::Variable, lang);
                    self.push(sym, p, seg_end - 1);
                }
            }
            p = seg_end + 1;
        }
        close + 1
    }

    /// The `,` (or `close`) ending the parameter starting at `p`: groups
    /// skipped, and before its default value `<...>` type arguments too.
    fn parameter_end(&self, mut p: usize, close: usize) -> usize {
        let mut angle = 0usize;
        let mut default = false;
        while p < close {
            match self.text(p) {
                "," if angle == 0 => return p,
                "=" => default = true,
                "<" if !default => angle += 1,
                ">" if !default && !(self.text(p - 1) == "-" && self.adjacent(p - 1, p)) => {
                    angle = angle.saturating_sub(1)
                }
                "(" | "[" | "{" => {
                    if let Some(x) = self.close_of(p).filter(|&x| x < close) {
                        p = x;
                    }
                }
                _ => {}
            }
            p += 1;
        }
        close
    }

    /// The `{ ... }` body of a type whose header continues at `k`:
    /// `(lo, close)` code positions, `close` exclusive.
    fn class_body(&self, mut k: usize, end: usize) -> Option<(usize, usize)> {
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

    /// Enum entries in `[lo, hi)`; returns where the members start (after
    /// the `;` ending the entries, or `hi`).
    fn enum_entries(&mut self, lo: usize, hi: usize) -> usize {
        let mut c = lo;
        while c < hi {
            if self.text(c) == ";" {
                return c + 1;
            }
            if self.text(c) == "," {
                c += 1;
                continue;
            }
            // Entries can only be followed by members after a `;`; a
            // declaration here means the list was left without one.
            if self.keyword_after_modifiers(c, hi).is_some() {
                return c;
            }
            let start = c;
            let mut name = None;
            while c < hi && !matches!(self.text(c), "," | ";") {
                if c > start && self.new_line(c) && self.keyword_after_modifiers(c, hi).is_some() {
                    break;
                }
                if name.is_none() && self.text(c) == "@" {
                    match self.after_modifier(c, hi) {
                        Some(n) => {
                            c = n;
                            continue;
                        }
                        None => return hi,
                    }
                }
                match self.text(c) {
                    "(" | "[" | "{" => match self.close_of(c).filter(|&x| x < hi) {
                        Some(x) => c = x,
                        None => return hi,
                    },
                    _ if name.is_none() && self.is_ident(c) => name = Some(c),
                    _ => {}
                }
                c += 1;
            }
            if let Some(n) = name {
                let sym = Sym::new(self.name(n), SymbolKind::Constant, "enum entry");
                self.push(sym, start, c - 1);
            }
        }
        hi
    }

    /// `package a.b` running to the end of `hi`.
    fn package(&mut self, start: usize, kw: usize, hi: usize) -> usize {
        let mut k = kw + 1;
        let mut name = String::new();
        while k < hi && !self.new_line(k) && (self.is_ident(k) || self.text(k) == ".") {
            name.push_str(self.text(k));
            k += 1;
        }
        if name.is_empty() || name.ends_with('.') {
            return kw;
        }
        let sym = Sym::new(name, SymbolKind::Module, "package");
        self.push(sym, start, hi - 1);
        self.body(k, hi, &Ctx::File);
        hi - 1
    }

    /// The name and receiver type of a `fun` whose header continues at `n`:
    /// `fun <T> Recv<T>.name(`, `fun ((Int) -> Unit).name(`, `fun name(`.
    /// The third value says whether it has a receiver.
    fn callable_name(&self, n: usize, end: usize) -> Option<(String, Option<String>, bool)> {
        let mut k = n;
        let mut params = Vec::new();
        if k <= end && self.text(k) == "<" {
            let close = self.angle_end(k, end + 1)?;
            params = self.type_params(k, close);
            k = close + 1;
        }
        if k <= end && self.text(k) == "(" {
            // A function-type receiver; otherwise an anonymous function.
            let close = self.close_of(k).filter(|&x| x < end)?;
            if self.text(close + 1) != "." {
                return None;
            }
            let (name, _, next) = self.receiver_chain(close + 2, end)?;
            return (next <= end && self.text(next) == "(").then_some((name, None, true));
        }
        let (name, owner, next) = self.receiver_chain(k, end)?;
        let receiver = owner.is_some();
        // `fun <T> T.ext()`: a type parameter names no declared type.
        let owner = owner.filter(|o| !params.contains(o));
        (next <= end && self.text(next) == "(").then_some((name, owner, receiver))
    }

    /// The names of the type parameters in the `<...>` from `open` to
    /// `close` (`T` and `R` in `<reified T : Any, out R>`).
    fn type_params(&self, open: usize, close: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        let mut expect = false;
        for k in open..close {
            match self.text(k) {
                "<" => {
                    depth += 1;
                    expect = depth == 1;
                }
                ">" if !(self.text(k - 1) == "-" && self.adjacent(k - 1, k)) => {
                    depth = depth.saturating_sub(1)
                }
                "," if depth == 1 => expect = true,
                "in" | "out" | "reified" if expect => {}
                _ if expect && self.is_ident(k) => {
                    out.push(self.name(k));
                    expect = false;
                }
                _ => expect = false,
            }
        }
        out
    }

    /// The name and receiver type of a `val`/`var` whose header continues
    /// at `n`; `None` for a destructuring declaration.
    fn property_name(&self, n: usize, end: usize) -> Option<(String, Option<String>)> {
        let mut k = n;
        let mut params = Vec::new();
        if k <= end && self.text(k) == "<" {
            let close = self.angle_end(k, end + 1)?;
            params = self.type_params(k, close);
            k = close + 1;
        }
        self.receiver_chain(k, end)
            .map(|(name, owner, _)| (name, owner.filter(|o| !params.contains(o))))
    }

    /// `A.B<T>?.name` from `k`: the last name, the simple type name before
    /// it (if any) and the position after the chain.
    fn receiver_chain(&self, k: usize, end: usize) -> Option<(String, Option<String>, usize)> {
        let mut names = Vec::new();
        let mut k = k;
        loop {
            if k > end || !self.is_ident(k) {
                return None;
            }
            names.push(k);
            k += 1;
            if k <= end && self.text(k) == "<" && self.adjacent(k - 1, k) {
                k = self.angle_end(k, end + 1)? + 1;
            }
            if k <= end && self.text(k) == "?" {
                k += 1;
            }
            if k < end && self.text(k) == "." && self.is_ident(k + 1) {
                k += 1;
                continue;
            }
            break;
        }
        let name = self.name(*names.last()?);
        let owner = (names.len() > 1).then(|| self.name(names[names.len() - 2]));
        Some((name, owner, k))
    }
}

/// A symbol before its span is known.
struct Sym {
    name: String,
    kind: SymbolKind,
    lang: &'static str,
    owner: Option<String>,
}

impl Sym {
    fn new(name: String, kind: SymbolKind, lang: &'static str) -> Self {
        Sym {
            name,
            kind,
            lang,
            owner: None,
        }
    }
}

#[cfg(test)]
mod tests;
