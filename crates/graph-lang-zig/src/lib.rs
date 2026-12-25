//! Zig extractor (`.zig`) and ZON extractor (`.zon`): token-stream
//! scanners, not parsers.
//!
//! Tokens come from the shared tokenizer, except comments, strings,
//! characters, quoted names and numbers, which [`lex`] finds first.
//! Declarations are found at file level and in container bodies:
//!
//! | Zig | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `const T = struct { ... }` (also `enum`, `union`, `opaque`, with `packed` / `bitpack` / `extern`) | Type | `struct`, `enum`, `union`, `opaque` |
//! | `const E = error { A, B }`, `const E = A \|\| B` | Type | `error_set` |
//! | the container a function returning `type` returns | Type, named as the function and nested in it | as above |
//! | `fn` in a container | Method | `function` |
//! | `fn` at file level (`extern` prototypes too) | Function | `function` |
//! | any other `const` | Constant | `const` |
//! | `var` | Variable | `var` |
//! | a field `name: T` of a struct or union (the file is a struct too) | Variable | `field` |
//! | a member of an `enum` | Constant | `enum_member` |
//! | a name in an `error { ... }` set | Constant | `error` |
//! | `test "name" { ... }`, `test name { ... }` | Function | `test` |
//!
//! A `const` whose value is an `if`, a `switch` or a labelled block that
//! picks between containers is a Type of the first one's kind, and the
//! members of all of them are found. A container used in another value or in
//! a field's type (`pos: struct { x: f32 }`, `foo(struct { ... })`) has no
//! name of its own: its members nest in the declaration that holds it. A
//! container's value (`struct { ... }{ .a = 1 }`, `struct { ... }.f`) leaves
//! the declaration a `const`. In the body of a function returning `type`,
//! local constants that hold a container are types too.
//!
//! A declaration spans from its first modifier (`pub`, `export`, ...; not a
//! `///` comment) through its `}` or `;`, a field through its last token
//! before the `,`. A quoted name `@"a b"` is named `a b`. Containers nested
//! more than [`MAX_DEPTH`] deep are not scanned. Unbalanced brackets do not
//! set `has_errors` (the scanner resynchronizes at a later line); an
//! unterminated string, character or quoted name does, and the file then
//! gets tokens only.
//!
//! Known limits: declarations inside the bodies of ordinary functions and
//! tests, unnamed tests, the fields of a container written in a parameter
//! or return type, tuple elements and `usingnamespace` are not symbols;
//! `const E = Other;` is a `const` whatever `Other` is.
//!
//! ZON holds data: see [`ZonExtractor`].
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;
mod zon;

pub use zon::{ZonExtractor, ZON_LANG_KINDS};

pub struct ZigExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `/*` not a comment.
pub const ZIG_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the Zig extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "struct",
    "enum",
    "union",
    "opaque",
    "error_set",
    "function",
    "const",
    "var",
    "field",
    "enum_member",
    "error",
    "test",
];

/// Zig's reserved words, with `usingnamespace` (until 0.14). `async` and
/// `await` (until 0.15) and `bitpack` (new) are names in other versions.
const KEYWORDS: &[&str] = &[
    "addrspace",
    "align",
    "allowzero",
    "and",
    "anyframe",
    "anytype",
    "asm",
    "break",
    "callconv",
    "catch",
    "comptime",
    "const",
    "continue",
    "defer",
    "else",
    "enum",
    "errdefer",
    "error",
    "export",
    "extern",
    "fn",
    "for",
    "if",
    "inline",
    "linksection",
    "noalias",
    "noinline",
    "nosuspend",
    "opaque",
    "or",
    "orelse",
    "packed",
    "pub",
    "resume",
    "return",
    "struct",
    "suspend",
    "switch",
    "test",
    "threadlocal",
    "try",
    "union",
    "unreachable",
    "usingnamespace",
    "var",
    "volatile",
    "while",
];

/// Container nesting past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

impl Extractor for ZigExtractor {
    fn language(&self) -> &str {
        "zig"
    }

    fn extensions(&self) -> &[&str] {
        &["zig"]
    }

    fn version(&self) -> String {
        format!("zig-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        // A word right after `.` is a field or enum literal name.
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

/// Symbols in Zig tokens (as produced by [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let mut s = Scanner {
        tokens,
        code: &code,
        closes: code_close_table(tokens, &code),
        out: Vec::new(),
        depth: 0,
    };
    s.body(0, code.len(), Ctx::File);
    s.out
}

/// What a container body belongs to.
#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    /// The file: a struct whose functions are Functions, not Methods.
    File,
    /// `struct` and `opaque`: a field needs its `: T`.
    Struct,
    /// `union`: a field may be a bare name.
    Union,
    Enum,
    /// `error { ... }`: names only.
    Error,
}

/// A container expression such as `struct { ... }` or `enum(u8) { ... }`.
struct Container {
    kind: &'static str,
    ctx: Ctx,
    /// The body's code positions `[lo, hi)`.
    lo: usize,
    hi: usize,
    /// The position after the container's `}`.
    next: usize,
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    /// [`code_close_table`] of `code`: closers found in one linear pass.
    closes: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    depth: usize,
}

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    /// The text at `c`, or `""` at or past `hi`.
    fn text(&self, c: usize, hi: usize) -> &str {
        if c < hi {
            &self.tok(c).text
        } else {
            ""
        }
    }

    /// Whether `c` holds a name: an identifier that is not reserved.
    fn is_name(&self, c: usize, hi: usize) -> bool {
        c < hi
            && self.tok(c).class == TokenClass::Identifier
            && !KEYWORDS.contains(&self.text(c, hi))
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        self.tok(a).span.end == self.tok(b).span.start
    }

    fn new_line(&self, c: usize) -> bool {
        c > 0 && self.tok(c).span.start_line > self.tok(c - 1).span.end_line
    }

    fn col(&self, c: usize) -> u32 {
        self.tok(c).span.start_col
    }

    /// The name a token stands for: `a b` for the quoted name `@"a b"`.
    fn name(&self, c: usize) -> String {
        unquoted(&self.tok(c).text).to_string()
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl::new(
            name,
            kind,
            Some(lang.to_string()),
            span_between(&self.tok(first).span, &self.tok(last).span),
        ));
    }

    /// Declarations and fields in code positions `[lo, hi)`.
    fn body(&mut self, lo: usize, hi: usize, ctx: Ctx) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        let mut c = lo;
        while c < hi {
            c = self.member(c, hi, ctx);
        }
        self.depth -= 1;
    }

    /// The member starting at `start`: records it and returns where the next
    /// one starts (always past `start`).
    fn member(&mut self, start: usize, hi: usize, ctx: Ctx) -> usize {
        let mut k = start;
        while matches!(
            self.text(k, hi),
            "pub" | "export" | "extern" | "inline" | "noinline" | "threadlocal" | "comptime"
        ) {
            k += 1;
            // `extern "c" fn`.
            if self.text(k - 1, hi) == "extern"
                && k < hi
                && self.tok(k).class == TokenClass::Literal
            {
                k += 1;
            }
        }
        if k >= hi {
            return hi;
        }
        match self.text(k, hi) {
            "const" | "var" if self.is_name(k + 1, hi) => self.variable(start, k, hi, false),
            "fn" if self.is_name(k + 1, hi) => self.function(start, k, hi, ctx),
            "test" => self.test(start, k, hi),
            // A `comptime { ... }` block.
            "{" => match self.closes[k].filter(|&x| x < hi) {
                Some(x) => x + 1,
                None => self.resync(k + 1, start, hi),
            },
            "}" | ")" | "]" | "," | ";" => k + 1,
            _ => {
                let end = self.item_end(k, start, hi);
                if self.is_name(k, hi) && !matches!(self.text(k, hi), "_") {
                    self.field(start, k, end, ctx);
                }
                if matches!(self.text(end, hi), "," | ";") {
                    end + 1
                } else {
                    end.max(start + 1)
                }
            }
        }
    }

    /// Where scanning resumes after an unclosed bracket: the first line from
    /// `k` on that starts at or left of the declaration at `start`.
    fn resync(&self, mut k: usize, start: usize, hi: usize) -> usize {
        while k < hi && !(self.new_line(k) && self.col(k) <= self.col(start)) {
            k += 1;
        }
        k
    }

    /// Whether a declaration must start at `k`, on its own line at or left of
    /// the one at `start`, which therefore lacks its `;` or `,`.
    fn decl_line(&self, k: usize, start: usize, hi: usize) -> bool {
        self.new_line(k)
            && self.col(k) <= self.col(start)
            && match self.text(k, hi) {
                "pub" | "usingnamespace" | "threadlocal" | "export" => true,
                "fn" => self.is_name(k + 1, hi),
                "const" | "var" => {
                    self.is_name(k + 1, hi) && matches!(self.text(k + 2, hi), "=" | ":")
                }
                "test" => self.text(k + 2, hi) == "{",
                _ => false,
            }
    }

    /// End (exclusive) of the comma-separated item from `k`: the first `,`
    /// or `;` outside brackets, an unmatched closer, or the next declaration.
    fn item_end(&self, mut k: usize, start: usize, hi: usize) -> usize {
        let from = k;
        while k < hi {
            match self.text(k, hi) {
                "," | ";" | ")" | "]" | "}" => return k,
                "(" | "[" | "{" => match self.closes[k].filter(|&x| x < hi) {
                    Some(x) => k = x + 1,
                    None => return self.resync(k + 1, start, hi),
                },
                _ if k > from && self.decl_line(k, start, hi) => return k,
                _ => k += 1,
            }
        }
        hi
    }

    /// The field (or enum member, or error) named at `k` in `[start, end)`.
    fn field(&mut self, start: usize, k: usize, end: usize, ctx: Ctx) {
        let typed = self.text(k + 1, end) == ":";
        let bare = k + 1 == end;
        let (kind, lang) = match ctx {
            Ctx::File | Ctx::Struct if typed => (SymbolKind::Variable, "field"),
            Ctx::Union if typed || bare => (SymbolKind::Variable, "field"),
            Ctx::Enum if bare || self.text(k + 1, end) == "=" => {
                (SymbolKind::Constant, "enum_member")
            }
            Ctx::Error if bare => (SymbolKind::Constant, "error"),
            _ => return,
        };
        self.push(self.name(k), kind, lang, start, end - 1);
        if typed {
            self.expr(k + 2, end, None);
        }
    }

    /// `test "name" { ... }` or `test name { ... }`, keyword at `k`.
    fn test(&mut self, start: usize, k: usize, hi: usize) -> usize {
        let named =
            k + 1 < hi && (self.tok(k + 1).class == TokenClass::Literal || self.is_name(k + 1, hi));
        let open = if named { k + 2 } else { k + 1 };
        if self.text(open, hi) != "{" {
            return k + 1;
        }
        let close = self.closes[open].filter(|&x| x < hi);
        let name = unquoted(self.text(k + 1, hi)).to_string();
        // `test ""` has no name either.
        if named && !name.starts_with('"') {
            let last = close.unwrap_or(open);
            self.push(name, SymbolKind::Function, "test", start, last);
        }
        close.map_or_else(|| self.resync(open + 1, start, hi), |x| x + 1)
    }

    /// `const x = ...;` or `var x: T = ...;` with its keyword at `k`. With
    /// `types_only` (inside a function returning `type`) it is recorded only
    /// when it is a type. Returns the position after its `;`.
    fn variable(&mut self, start: usize, k: usize, hi: usize, types_only: bool) -> usize {
        let n = k + 1;
        let mut eq = None;
        let mut merge = false;
        let mut e = n + 1;
        while e < hi {
            match self.text(e, hi) {
                ";" | ")" | "]" | "}" => break,
                "(" | "[" | "{" => match self.closes[e].filter(|&x| x < hi) {
                    Some(x) => e = x,
                    None => {
                        e = self.resync(e + 1, start, hi);
                        break;
                    }
                },
                "=" if eq.is_none() => eq = Some(e),
                // `A || B`: only error sets are merged.
                "|" if eq.is_some() && self.text(e + 1, hi) == "|" && self.adjacent(e, e + 1) => {
                    merge = true;
                }
                _ if self.decl_line(e, start, hi) => break,
                _ => {}
            }
            e += 1;
        }
        let e = e.min(hi);
        let semi = self.text(e, hi) == ";";
        let last = if semi { e } else { e - 1 };
        let init = eq.map_or(e, |q| q + 1);
        let ty = if merge {
            Some("error_set")
        } else {
            self.type_of(init, e)
        };
        match ty {
            Some(kind) => self.push(self.name(n), SymbolKind::Type, kind, start, last),
            None if types_only => {}
            None if self.text(k, hi) == "var" => {
                self.push(self.name(n), SymbolKind::Variable, "var", start, last);
            }
            None => self.push(self.name(n), SymbolKind::Constant, "const", start, last),
        }
        if ty.is_some() || !types_only {
            // A container may also stand in the declared type.
            self.expr(n + 1, e, None);
        }
        last + 1
    }

    /// The kind of container the value in `[lo, hi)` is, if it is one: the
    /// container itself, or a branch of the `if`, `switch` or labelled block
    /// that makes up the value.
    fn type_of(&self, mut lo: usize, hi: usize) -> Option<&'static str> {
        if self.text(lo, hi) == "comptime" {
            lo += 1;
        }
        let mut c = lo;
        while matches!(self.text(c, hi), "extern" | "packed" | "bitpack") {
            c += 1;
        }
        if let Some(x) = self.container(c, hi) {
            return self.whole_value(&x, hi).then_some(x.kind);
        }
        let picks = matches!(self.text(lo, hi), "if" | "switch")
            || (self.is_name(lo, hi)
                && self.text(lo + 1, hi) == ":"
                && self.text(lo + 2, hi) == "{");
        if !picks {
            return None;
        }
        while c < hi {
            if let Some(x) = self.container(c, hi) {
                if self.branch(c, lo) && self.whole_value(&x, hi) {
                    return Some(x.kind);
                }
                c = x.next;
                continue;
            }
            match self.text(c, hi) {
                // An argument or a condition is no branch.
                "(" => c = self.closes[c].filter(|&x| x < hi).unwrap_or(c) + 1,
                _ => c += 1,
            }
        }
        None
    }

    /// Whether the container `x` is a value by itself, not the type of a
    /// literal (`struct { ... }{}`) or the base of a member access.
    fn whole_value(&self, x: &Container, hi: usize) -> bool {
        !matches!(self.text(x.next, hi), "{" | ".")
    }

    /// Whether the container at `c` stands where an `if`, `else`, `=>` or
    /// `break :label` puts its value.
    fn branch(&self, mut c: usize, lo: usize) -> bool {
        while c > lo && matches!(self.text(c - 1, c), "extern" | "packed" | "bitpack") {
            c -= 1;
        }
        if c <= lo {
            return false;
        }
        match self.text(c - 1, c) {
            ")" | "else" | "|" => true,
            ">" => c >= lo + 2 && self.text(c - 2, c) == "=",
            _ => c >= lo + 3 && self.text(c - 2, c) == ":" && self.text(c - 3, c) == "break",
        }
    }

    /// The container expression whose keyword is at `c`, if there is one.
    fn container(&self, c: usize, hi: usize) -> Option<Container> {
        let (kind, ctx) = match self.text(c, hi) {
            "struct" => ("struct", Ctx::Struct),
            "enum" => ("enum", Ctx::Enum),
            "union" => ("union", Ctx::Union),
            "opaque" => ("opaque", Ctx::Struct),
            "error" => ("error_set", Ctx::Error),
            _ => return None,
        };
        let mut open = c + 1;
        // `enum(u8)`, `packed struct(u32)`, `union(enum)`.
        if ctx != Ctx::Error && self.text(open, hi) == "(" {
            open = self.closes[open].filter(|&x| x < hi)? + 1;
        }
        if self.text(open, hi) != "{" {
            return None;
        }
        let close = self.closes[open].filter(|&x| x < hi);
        Some(Container {
            kind,
            ctx,
            lo: open + 1,
            hi: close.unwrap_or(hi),
            next: close.map_or(hi, |x| x + 1),
        })
    }

    /// Scans the containers in the expression (or function body) `[lo, hi)`.
    /// `returns` names the function returning `type` whose body it is: a
    /// container it returns is a Type of that name.
    fn expr(&mut self, lo: usize, hi: usize, returns: Option<&str>) {
        let mut c = lo;
        // In a `return` statement, outside its call arguments.
        let mut returning = false;
        let mut args_end = lo;
        while c < hi {
            if let Some(x) = self.container(c, hi) {
                if let Some(name) = returns {
                    if returning && c >= args_end && self.whole_value(&x, hi) {
                        let mut first = c;
                        while first > lo
                            && matches!(self.text(first - 1, hi), "extern" | "packed" | "bitpack")
                        {
                            first -= 1;
                        }
                        let last = x.next.min(hi) - 1;
                        self.push(name.to_string(), SymbolKind::Type, x.kind, first, last);
                    }
                }
                self.body(x.lo, x.hi, x.ctx);
                c = x.next;
                continue;
            }
            match self.text(c, hi) {
                "return" => returning = true,
                ";" => returning = false,
                "(" => {
                    if let Some(x) = self.closes[c].filter(|&x| x < hi) {
                        args_end = args_end.max(x);
                    }
                }
                "const"
                    if self.is_name(c + 1, hi)
                        && c > lo
                        && self.depth < MAX_DEPTH
                        && matches!(self.text(c - 1, hi), "{" | "}" | ";" | "comptime") =>
                {
                    self.depth += 1;
                    c = self.variable(c, c, hi, true);
                    self.depth -= 1;
                    continue;
                }
                _ => {}
            }
            c += 1;
        }
    }

    /// `fn name(...) T { ... }` or a prototype, with its keyword at `k`;
    /// returns the position after it.
    fn function(&mut self, start: usize, k: usize, hi: usize, ctx: Ctx) -> usize {
        let kind = if ctx == Ctx::File {
            SymbolKind::Function
        } else {
            SymbolKind::Method
        };
        let name = self.name(k + 1);
        let mut c = k + 2;
        // The return type may hold braces: `error{A}!T`, `struct { ... }`,
        // `switch (x) { ... }`.
        let mut switch = false;
        let mut end = None;
        while c < hi {
            match self.text(c, hi) {
                ";" => {
                    end = Some((c, c));
                    break;
                }
                "}" | ")" | "]" => break,
                "{" if switch => {
                    switch = false;
                    match self.closes[c].filter(|&x| x < hi) {
                        Some(x) => c = x,
                        None => break,
                    }
                }
                "{" => {
                    end = Some((c, self.closes[c].filter(|&x| x < hi).unwrap_or(c)));
                    break;
                }
                "(" | "[" => match self.closes[c].filter(|&x| x < hi) {
                    Some(x) => c = x,
                    None => break,
                },
                "switch" => switch = true,
                _ if self.decl_line(c, start, hi) => break,
                _ => {
                    if let Some(x) = self.container(c, hi) {
                        c = x.next;
                        continue;
                    }
                    // A labelled block: `blk: { ... }`.
                    if self.text(c, hi) == ":" && self.text(c + 1, hi) == "{" {
                        switch = true;
                    }
                }
            }
            c += 1;
        }
        let Some((open, close)) = end else {
            // No body and no `;`: the header up to where it broke off.
            let last = c.min(hi).max(k + 2) - 1;
            self.push(name, kind, "function", start, last);
            return self.resync(last + 1, start, hi);
        };
        self.push(name.clone(), kind, "function", start, close);
        if self.text(open, hi) == ";" {
            return open + 1;
        }
        if open == close {
            // The body never closes.
            return self.resync(open + 1, start, hi);
        }
        if self.text(open - 1, hi) == "type" {
            self.expr(open + 1, close, Some(&name));
        }
        close + 1
    }
}

/// The text of a name or string token without its `@"..."` or `"..."` and
/// the whitespace just inside them (a blank one is kept whole, as a name).
fn unquoted(text: &str) -> &str {
    text.strip_prefix('@')
        .unwrap_or(text)
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(text)
}

#[cfg(test)]
mod tests;
