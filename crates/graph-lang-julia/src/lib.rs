//! Julia extractor (`.jl`): a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer, except comments, strings,
//! commands, characters and numbers, which [`lex`] finds first. Brackets and
//! `... end` blocks are matched together in one pass, so the `end` of an
//! index (`a[end]`) and the `for` of a comprehension do not disturb the
//! blocks around them. Declarations are found
//! at the top level of the file and of its modules:
//!
//! | Julia | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `module M` / `baremodule M` | Module | the keyword |
//! | `function f(x) ... end`, `function f end`, `f(x) = ...` | Function | `function` |
//! | a constructor in a `struct` body | Method | `function` |
//! | `function (f::Foo)(x)`, `(f::Foo)(x) = ...` | Method named `Foo`, with it as owner hint | `function` |
//! | `macro m(x)` | Function | `macro` |
//! | `struct T` / `mutable struct T` | Type | `struct` |
//! | `abstract type T` / `primitive type T` | Type | `abstract_type` / `primitive_type` |
//! | `@enum T a b` | Type | `enum` |
//! | a value of an `@enum` | Constant | `enum_value` |
//! | a field of a `struct` | Variable | `field` |
//! | `const x = ...`, `const V{T} = ...` | Constant | `const` |
//!
//! A function added to another module (`Base.show(io, x) = ...`,
//! `function Base.:+(a, b)`) is named by its last segment (`show`, `+`): the
//! module is no type, so it is not an owner hint. A macro is named without
//! its `@`, `var"a b"` is `a b`.
//!
//! The blocks a declaration may stand in at the top level (`if`, `@static
//! if`, `begin`, `let`, `for`, `while`, `try`, `typegroup`,
//! `@testset "x" begin`) are
//! scanned; function bodies, `do` and `quote` blocks and blocks that are part
//! of an expression (`x = let ... end`) are not (no local declarations). A
//! declaration spans from the first macro before it (`@inline`,
//! `Base.@kwdef`; not a docstring) through its `end`, or through the last
//! token of its expression, which goes on after a line that ends with an
//! operator or a `,`. A short-form function needs its `(` right after the
//! name, and an `=`; in `a, b = 1, 2` each name of a `const` is a symbol.
//! A declaration nested in [`MAX_DEPTH`] (64) or more others is not a
//! symbol; what follows the nest is found as usual.
//!
//! Unbalanced brackets and blocks do not set `has_errors`: an unmatched
//! opener is ignored, and a function without its `end` spans its header. An
//! unterminated string, command, interpolation or block comment does, and
//! the file then gets tokens only.
//!
//! Known limits: a name made by a macro (`@eval $f(x) = ...`) and an infix
//! definition (`a + b = ...`) are not symbols; neither are globals that are
//! not `const`, a short form on the line of its block's condition (`if c f(x)
//! = 1 end`) and one after a call as the argument of a macro (`@memoize
//! LRU(maxsize=1) f(x) = 1`). The symbolic variables of a few macros
//! (`@variables x(t) = 0.0`) look like short forms and are skipped.
//! `function @main(args)` is named `main`. Fields and types of Julia before
//! 0.6 (`type T`, `immutable T`) are found, its one-line `abstract T` is not.
use graph_core::scan::{code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;

pub struct JuliaExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` (rationals) and `/*` not comments.
pub const JULIA_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// The macros of ModelingToolkit.jl, Symbolics.jl and Catalyst.jl that
/// declare symbolic variables: in `@variables x(t) = 0.0` (or a `begin ...
/// end` block of such lines) `x(t)` is a variable that depends on `t`, with a
/// default, and no function, though it reads as one. JuMP.jl has a
/// `@variables` too, whose block holds no functions either.
const VARIABLE_MACROS: &[&str] = &[
    "variables",
    "parameters",
    "constants",
    "independent_variables",
    "discretes",
    "brownians",
    "brownian",
    "poissonians",
    "species",
];

/// What the last macro before a declaration is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    /// `@enum`
    Enum,
    /// One of [`VARIABLE_MACROS`].
    Variables,
    Other,
}

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "module",
    "baremodule",
    "function",
    "macro",
    "struct",
    "abstract_type",
    "primitive_type",
    "enum",
    "enum_value",
    "field",
    "const",
];

/// Julia's reserved words, with `where`. `mutable`, `abstract`,
/// `primitive`, `type`, `in` and `isa` are names in other places.
const KEYWORDS: &[&str] = &[
    "baremodule",
    "begin",
    "break",
    "catch",
    "const",
    "continue",
    "do",
    "else",
    "elseif",
    "end",
    "export",
    "false",
    "finally",
    "for",
    "function",
    "global",
    "if",
    "import",
    "let",
    "local",
    "macro",
    "module",
    "quote",
    "return",
    "struct",
    "true",
    "try",
    "using",
    "where",
    "while",
];

impl Extractor for JuliaExtractor {
    fn language(&self) -> &str {
        "julia"
    }

    fn extensions(&self) -> &[&str] {
        &["jl"]
    }

    fn version(&self) -> String {
        // `deep1`: symbols nest to `MAX_DEPTH` at most (#463).
        format!("julia-scan-1+deep1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        mark_keywords(&mut tokens, KEYWORDS, |t, i| {
            is_escaped(
                i,
                |k| t.get(k),
                |a, b| t.get(b).is_some_and(|b| t[a].span.end == b.span.start),
            )
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// Whether the word at `i` is a plain name for what stands next to it: a
/// field (`x.end`), a macro (`@if`), a symbol (`:end`, but not the range
/// `1:end`) or a part of a longer name (`export!`, `∂end`, `v!end`).
fn is_escaped<'t>(
    i: usize,
    tok: impl Fn(usize) -> Option<&'t TokenDecl>,
    adjacent: impl Fn(usize, usize) -> bool,
) -> bool {
    let text = |k: usize| tok(k).map_or("", |t| t.text.as_str());
    if text(i + 1) == "!" && adjacent(i, i + 1) && !(text(i + 2) == "=" && adjacent(i + 1, i + 2)) {
        return true;
    }
    if adjacent(i, i + 1) && tok(i + 1).is_some_and(word_mark) {
        return true;
    }
    if i == 0 || !adjacent(i - 1, i) {
        return false;
    }
    // `∂end`, `v!end`, but not `!end`.
    let mut k = i - 1;
    while text(k) == "!" && k > 0 && adjacent(k - 1, k) {
        k -= 1;
    }
    if tok(k).is_some_and(|t| {
        word_mark(t)
            || (k + 1 < i && matches!(t.class, TokenClass::Identifier | TokenClass::Keyword))
    }) {
        return true;
    }
    let before = i > 1 && adjacent(i - 2, i - 1);
    match text(i - 1) {
        "@" => true,
        "." => !(before && text(i - 2) == "."),
        ":" => {
            !before
                || !(matches!(text(i - 2), ")" | "]" | "}" | "'" | ":")
                    || tok(i - 2).is_some_and(|t| {
                        matches!(t.class, TokenClass::Identifier | TokenClass::Literal)
                            || t.class == TokenClass::Keyword
                            || word_mark(t)
                    }))
        }
        _ => false,
    }
}

/// A character of an identifier that is no operator. Beyond letters and
/// digits, Julia takes combining marks, primes, some mathematical symbols
/// (`∇f`, `∂x`, `x′`, `x̂`) and emoji.
fn ident_char(c: char) -> bool {
    c.is_alphanumeric()
        || c == '_'
        || matches!(c,
            '\u{300}'..='\u{36f}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{2032}'..='\u{2037}'
            | '\u{2057}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{2202}'
            | '\u{2205}'..='\u{2207}'
            | '\u{220e}'..='\u{2211}'
            | '\u{221e}'..='\u{2222}'
            | '\u{222b}'..='\u{2233}'
            | '\u{22a4}'
            | '\u{22a5}'
            | '\u{22be}'..='\u{22c3}'
            | '\u{25a0}'..='\u{27bf}'
            | '\u{2b00}'..='\u{2bff}'
            | '\u{fe0f}'
            | '\u{1f000}'..='\u{1faff}')
}

/// Whether the tokenizer gave a token of its own to a character that is part
/// of a Julia name.
fn word_mark(t: &TokenDecl) -> bool {
    t.class == TokenClass::Punctuation
        && !t.text.is_ascii()
        && t.text.chars().next().is_some_and(ident_char)
}

/// Symbols in Julia tokens (as produced by [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let toks: Vec<&TokenDecl> = code.iter().map(|&i| &tokens[i]).collect();
    let n = toks.len();
    let mut s = Scanner {
        toks,
        closes: vec![None; n],
        keyword: vec![false; n],
        body: 0,
        no_assign: 0,
        condition: 0,
        out: Vec::new(),
    };
    s.blocks();
    s.scan();
    let mut out = s.out;
    cap_nesting(&mut out);
    out
}

/// Declarations nested in this many others or more are not reported (#463):
/// the store's work for a symbol grows with its depth. What follows the nest
/// is.
pub const MAX_DEPTH: usize = 64;

/// Drops the symbols nested in [`MAX_DEPTH`] others, and keeps the order.
/// `syms` must be in source order, an enclosing symbol before what it
/// contains.
fn cap_nesting(syms: &mut Vec<SymbolDecl>) {
    // Ends of the symbols around the current one.
    let mut open: Vec<u32> = Vec::new();
    syms.retain(|s| {
        while open.last().is_some_and(|&end| end <= s.span.start) {
            open.pop();
        }
        let keep = open.len() < MAX_DEPTH;
        if keep {
            open.push(s.span.end);
        }
        keep
    });
}

/// An open bracket or block, for [`Scanner::blocks`].
struct Open {
    pos: usize,
    /// `(`, `[`, `{`, or `e` for a block closed by `end`.
    kind: u8,
}

/// What encloses a declaration: a module or the file, or a struct body.
#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    Module,
    Struct,
}

struct Scanner<'a> {
    /// Code tokens (comments dropped).
    toks: Vec<&'a TokenDecl>,
    /// The closer of each bracket and block keyword that has one.
    closes: Vec<Option<usize>>,
    /// Whether a token is a reserved word used as one: not a name after `.`,
    /// `:` or `@`, not the `end` of an index.
    keyword: Vec<bool>,
    /// Where the body of the last struct starts, for one on its header's line.
    body: usize,
    /// Every `where` or return type that starts before it has no `=`: a scan
    /// for one failed there.
    no_assign: usize,
    /// The line of the last block keyword that a condition may follow.
    condition: u32,
    out: Vec<SymbolDecl>,
}

impl Scanner<'_> {
    /// The text at `c`, or `""` past the end.
    fn text(&self, c: usize) -> &str {
        self.toks.get(c).map_or("", |t| &t.text)
    }

    fn class(&self, c: usize) -> Option<TokenClass> {
        self.toks.get(c).map(|t| t.class)
    }

    /// Whether `b` starts where `a` ends.
    fn adjacent(&self, a: usize, b: usize) -> bool {
        b < self.toks.len() && self.toks[a].span.end == self.toks[b].span.start
    }

    fn new_line(&self, c: usize) -> bool {
        c == 0
            || (c < self.toks.len()
                && self.toks[c].span.start_line > self.toks[c - 1].span.end_line)
    }

    /// The reserved word at `c`, `""` if it is not used as one.
    fn word(&self, c: usize) -> &str {
        if self.keyword.get(c) == Some(&true) {
            self.text(c)
        } else {
            ""
        }
    }

    /// Whether the token at `c` ends a value.
    fn operand(&self, mut c: usize) -> bool {
        // `f!`
        while self.text(c) == "!" && c > 0 && self.adjacent(c - 1, c) {
            c -= 1;
        }
        let t = self.toks[c];
        match t.class {
            TokenClass::Literal => true,
            TokenClass::Identifier => {
                !self.keyword[c] || matches!(t.text.as_str(), "end" | "true" | "false")
            }
            _ => match t.text.as_str() {
                ")" | "]" | "}" => true,
                _ => word_mark(t),
            },
        }
    }

    /// Matches brackets and blocks, and settles which words are keywords.
    ///
    /// Only the top of the stack is looked at, except that a closing bracket
    /// drops what is open above its opener, if there is one. So an `end`
    /// that is a value (`a[end]`) closes nothing, and a `begin`, `for` or
    /// `if` that opens no block (`a[begin]`, a comprehension) is dropped with
    /// its brackets.
    fn blocks(&mut self) {
        let mut open: Vec<Open> = Vec::new();
        // Open brackets of each kind.
        let mut count = [0usize; 3];
        let slot = |kind: u8| match kind {
            b'(' => 0,
            b'[' => 1,
            _ => 2,
        };
        for c in 0..self.toks.len() {
            let t = self.toks[c];
            match t.text.as_str() {
                b @ ("(" | "[" | "{") => {
                    let kind = b.as_bytes()[0];
                    count[slot(kind)] += 1;
                    open.push(Open { pos: c, kind });
                }
                b @ (")" | "]" | "}") => {
                    let kind = match b {
                        ")" => b'(',
                        "]" => b'[',
                        _ => b'{',
                    };
                    if count[slot(kind)] == 0 {
                        continue;
                    }
                    while let Some(o) = open.pop() {
                        if o.kind != b'e' {
                            count[slot(o.kind)] -= 1;
                        }
                        if o.kind == kind {
                            self.closes[o.pos] = Some(c);
                            break;
                        }
                    }
                }
                w if t.class == TokenClass::Identifier => {
                    let toks = &self.toks;
                    let escaped = is_escaped(
                        c,
                        |k| toks.get(k).copied(),
                        |a, b| {
                            toks.get(b)
                                .is_some_and(|b| toks[a].span.end == b.span.start)
                        },
                    );
                    if escaped {
                        continue;
                    }
                    let block = open.last().is_none_or(|o| o.kind == b'e');
                    let opens = match w {
                        "end" => {
                            if let Some(o) = open.last().filter(|_| block) {
                                self.closes[o.pos] = Some(c);
                                self.keyword[c] = true;
                                open.pop();
                            }
                            continue;
                        }
                        "begin" | "for" | "if" | "function" | "macro" | "struct" | "module"
                        | "baremodule" | "quote" | "let" | "while" | "try" | "do" => true,
                        "abstract" | "primitive" => {
                            self.text(c + 1) == "type"
                                && !self.new_line(c + 1)
                                && self.class(c + 2) == Some(TokenClass::Identifier)
                        }
                        // Julia 1.14; a name in other places.
                        "typegroup" => {
                            (self.new_line(c) || self.text(c - 1) == ";" || self.operand(c - 1))
                                && (matches!(
                                    self.text(c + 1),
                                    "struct" | "mutable" | "abstract" | "primitive" | "@"
                                ) || self.text(c + 1).starts_with('"'))
                        }
                        // Before Julia 0.6: `type T ... end`.
                        "type" | "immutable" => {
                            block && self.new_line(c) && self.old_type_header(c)
                        }
                        _ => {
                            self.keyword[c] = KEYWORDS.contains(&w);
                            false
                        }
                    };
                    if opens {
                        self.keyword[c] = true;
                        open.push(Open { pos: c, kind: b'e' });
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether the line that starts with the `type` or `immutable` at `c` is
    /// the header of a type of Julia before 0.6: `type T`, `type T{A} <: B`.
    /// Both words are names today, and only `in`, `isa` and `where` may
    /// follow a name (`type isa DataType && return`).
    fn old_type_header(&self, c: usize) -> bool {
        let same_line = |k: usize| k < self.toks.len() && !self.new_line(k);
        let name = |k: usize| {
            same_line(k)
                && self.class(k) == Some(TokenClass::Identifier)
                && !matches!(self.text(k), "in" | "isa")
                && !KEYWORDS.contains(&self.text(k))
        };
        // Past `{...}` on the line, or `None`: its closer is not known yet.
        let params = |mut k: usize| {
            if self.text(k) != "{" || !self.adjacent(k - 1, k) {
                return Some(k);
            }
            let mut depth = 0usize;
            while same_line(k) {
                match self.text(k) {
                    "{" => depth += 1,
                    "}" => depth -= 1,
                    _ => {}
                }
                k += 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            None
        };
        let mut k = c + 1;
        if !name(k) {
            return false;
        }
        let Some(next) = params(k + 1) else {
            return false;
        };
        k = next;
        if same_line(k + 1) && self.text(k) == "<" && self.text(k + 1) == ":" {
            k += 2;
            while name(k) {
                let Some(next) = params(k + 1) else {
                    return false;
                };
                k = next;
                if self.text(k) != "." {
                    break;
                }
                k += 1;
            }
        }
        !same_line(k) || matches!(self.text(k), ";" | "end")
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl::new(
            name,
            kind,
            Some(lang.to_string()),
            span_between(&self.toks[first].span, &self.toks[last].span),
        ));
    }

    /// Walks the file once; blocks that are not scanned are jumped over.
    fn scan(&mut self) {
        let mut ctx: Vec<(usize, Ctx)> = Vec::new();
        let mut c = 0;
        while c < self.toks.len() {
            while ctx.last().is_some_and(|&(hi, _)| c >= hi) {
                ctx.pop();
            }
            let starts = self.new_line(c)
                || c == self.body
                || self.follows_condition(c)
                || self.text(c - 1) == ";"
                || matches!(
                    self.word(c - 1),
                    "begin" | "else" | "try" | "finally" | "typegroup"
                );
            c = if starts {
                self.statement(c, &mut ctx)
            } else {
                self.skip(c)
            };
        }
    }

    /// Whether a declaration follows the condition of its block on the same
    /// line: `if c struct T end end`.
    fn follows_condition(&self, c: usize) -> bool {
        self.toks[c].span.start_line == self.condition
            && (matches!(
                self.word(c),
                "function" | "macro" | "struct" | "const" | "abstract" | "primitive"
            ) || (self.text(c) == "mutable" && self.word(c + 1) == "struct"))
            && self.operand(c - 1)
    }

    /// The position after the token at `c` with the bracket group or block
    /// it opens.
    fn skip(&self, c: usize) -> usize {
        self.closes[c].unwrap_or(c) + 1
    }

    /// The statement at `start`: records what it declares and returns where
    /// to go on (always past `start`).
    fn statement(&mut self, start: usize, ctx: &mut Vec<(usize, Ctx)>) -> usize {
        let inside = ctx.last().map_or(Ctx::Module, |&(_, c)| c);
        // A docstring on the line of its declaration.
        if self.text(start).starts_with('"')
            && self.class(start) == Some(TokenClass::Literal)
            && start + 1 < self.toks.len()
            && !self.new_line(start + 1)
            && (self.name(start + 1).is_some()
                || self.keyword[start + 1]
                || self.text(start + 1) == "@")
        {
            return self.statement(start + 1, ctx);
        }
        // `@main(args) = ...` defines `main`, it is no call.
        if self.is_main(start) {
            if let Some(next) = self.short_form(start, start, inside) {
                return next;
            }
        }
        let Some((p, macro_kind)) = self.macros(start) else {
            return self.skip(start);
        };
        // Nothing follows the macros on their line, or in what encloses them.
        let hi = ctx.last().map_or(self.toks.len(), |x| x.0);
        if p > start && (p >= hi || self.new_line(p)) {
            return p;
        }
        match macro_kind {
            Last::Enum => return self.enumeration(start, p),
            // Past the whole list, or the `begin ... end` around it.
            Last::Variables => return self.statement_end(p) + 1,
            Last::Other => {}
        }
        if let Some(next) = self.declaration(start, p, ctx) {
            return next;
        }
        if let Some(next) = self.short_form(start, p, inside) {
            return next;
        }
        if p > start {
            if let Some(next) = self.after_arguments(start, p, inside) {
                return next;
            }
        }
        if inside == Ctx::Struct {
            return self.field(start, p);
        }
        // `@testset "a" verbose = true begin`, `@memoize Dict function f`,
        // `@eval Base module M`.
        if p > start {
            if let Some(k) = self.block_argument(p) {
                if let Some(next) = self.declaration(start, k, ctx) {
                    return next;
                }
            }
        }
        self.skip(p).max(start + 1)
    }

    /// What the keyword at `p` declares, for the statement at `start`;
    /// returns where to go on, or `None` if there is no keyword.
    fn declaration(
        &mut self,
        start: usize,
        p: usize,
        ctx: &mut Vec<(usize, Ctx)>,
    ) -> Option<usize> {
        let inside = ctx.last().map_or(Ctx::Module, |&(_, c)| c);
        Some(match self.word(p) {
            "function" | "macro" => self.long_form(start, p, inside),
            "struct" | "type" | "immutable" => self.structure(start, p, ctx),
            w @ ("abstract" | "primitive") => {
                let lang = match w {
                    "abstract" => "abstract_type",
                    _ => "primitive_type",
                };
                let Some((name, next)) = self.name(p + 2) else {
                    return Some(p + 1);
                };
                let last = self.closes[p].unwrap_or(next - 1);
                self.push(name, SymbolKind::Type, lang, start, last);
                last + 1
            }
            w @ ("module" | "baremodule") => {
                let lang = w.to_string();
                let Some((name, next)) = self.name(p + 1) else {
                    return Some(p + 1);
                };
                let last = self.closes[p].unwrap_or(next - 1);
                self.push(name, SymbolKind::Module, &lang, start, last);
                if let Some(end) = self.closes[p] {
                    ctx.push((end, Ctx::Module));
                }
                next
            }
            // Their declarations are at the level of the block.
            "if" | "for" | "while" | "let" | "begin" | "try" | "typegroup" => {
                self.condition = self.toks[p].span.start_line;
                p + 1
            }
            "const" if inside == Ctx::Module => self.constant(start, p + 1),
            "global" if self.word(p + 1) == "const" => self.constant(start, p + 2),
            "global" => {
                // `global @inline function f`.
                let k = match self.macros(p + 1) {
                    Some((k, Last::Other)) => k,
                    _ => p + 1,
                };
                if self.word(k) == "function" && !self.new_line(k) {
                    self.long_form(start, k, inside)
                } else {
                    self.short_form(start, k, inside).unwrap_or(p + 1)
                }
            }
            "const" => self.field(start, p + 1),
            "" if self.text(p) == "mutable" && self.word(p + 1) == "struct" => {
                self.structure(start, p + 1, ctx)
            }
            "" => return None,
            _ => self.skip(p),
        })
    }

    /// The block or declaration that is the last argument of the macro call
    /// whose arguments start at `p`, on the same line and not part of an
    /// expression.
    fn block_argument(&self, p: usize) -> Option<usize> {
        let mut k = p;
        while k < self.toks.len() && self.text(k) != ";" && !(k > p && self.new_line(k)) {
            match self.word(k) {
                "" | "true" | "false" => k = self.skip(k),
                _ if k > p && self.operand(k - 1) => return Some(k),
                // Part of an expression, and so is what follows.
                _ => return None,
            }
        }
        None
    }

    /// The short-form function that is the last argument of the macro call
    /// whose arguments start at `p`, after symbols (`@constprop :aggressive
    /// f(x) = 1`) or the names of types and modules (`@memoize Dict f(x) =
    /// 1`). Any other argument, a call such as `X(t)` included, may well be
    /// the first of a list of variables (`@m X(t) Y(t) = 1`).
    fn after_arguments(&mut self, start: usize, p: usize, inside: Ctx) -> Option<usize> {
        let mut k = p;
        loop {
            // `!:nothrow`
            if self.text(k) == "!" && self.text(k + 1) == ":" && self.adjacent(k, k + 1) {
                k += 1;
            }
            if self.text(k) == "@" {
                // `@constprop :none @inline f(x) = 1`.
                match self.macros(k)? {
                    (next, Last::Other) if next > k => k = next,
                    _ => return None,
                }
            } else {
                k = self.plain_argument(k)?;
            }
            if k >= self.toks.len() || self.new_line(k) {
                return None;
            }
            if let Some(next) = self.short_form(start, k, inside) {
                return Some(next);
            }
        }
    }

    /// The position after the symbol, type or module at `k`.
    fn plain_argument(&self, mut k: usize) -> Option<usize> {
        if self.text(k) == ":" && self.adjacent(k, k + 1) {
            return Some(self.name(k + 1)?.1);
        }
        loop {
            let (name, next) = self.name(k)?;
            if !name.starts_with(char::is_uppercase) {
                return None;
            }
            k = self.after_params(next);
            if self.text(k) != "." {
                break;
            }
            k += 1;
        }
        Some(k)
    }

    /// The position after the macros at `p` (`@inline`, `Base.@kwdef`, `@doc
    /// "..."`) that a declaration may follow, and what the last one is.
    /// `None` if a macro call in brackets makes up the statement.
    fn macros(&self, start: usize) -> Option<(usize, Last)> {
        let mut p = start;
        loop {
            // The arguments of a macro are on its line.
            if p > start && self.new_line(p) {
                return Some((p, Last::Other));
            }
            let mut q = p;
            while self.class(q) == Some(TokenClass::Identifier)
                && !self.keyword[q]
                && self.text(q + 1) == "."
                && self.adjacent(q + 1, q + 2)
            {
                q += 2;
            }
            // The broadcast macro, `@. f(x) = ...`.
            if self.text(q) == "@" && self.text(q + 1) == "." && self.adjacent(q, q + 1) {
                p = q + 2;
                continue;
            }
            if self.text(q) != "@"
                || self.class(q + 1) != Some(TokenClass::Identifier)
                || !self.adjacent(q, q + 1)
            {
                return Some((p, Last::Other));
            }
            q += 1;
            while self.text(q + 1) == "."
                && self.class(q + 2) == Some(TokenClass::Identifier)
                && self.adjacent(q, q + 1)
            {
                q += 2;
            }
            p = q + 1;
            let name = self.text(q);
            if name == "enum" {
                return Some((p, Last::Enum));
            }
            if VARIABLE_MACROS.contains(&name) {
                return Some((p, Last::Variables));
            }
            // `@deprecate(f, g)`, `@m(x) function f`.
            if self.text(p) == "(" && self.adjacent(q, p) {
                p = self.skip(p);
                if p >= self.toks.len() || self.new_line(p) {
                    return None;
                }
            }
            // `@doc "..." f(x) = 1`, `@doc raw"..." f(x) = 1`.
            if self.class(p) == Some(TokenClass::Identifier)
                && !self.keyword[p]
                && !self.new_line(p)
                && self.class(p + 1) == Some(TokenClass::Literal)
                && self.adjacent(p, p + 1)
            {
                p += 1;
            }
            if self.class(p) == Some(TokenClass::Literal) && !self.new_line(p) {
                p += 1;
            }
        }
    }

    /// The name at `p`: an identifier with the marks the tokenizer splits
    /// off (`push!`, `∇f`, `x̂`), or `var"..."`; and the position after it.
    fn name(&self, p: usize) -> Option<(String, usize)> {
        let t = self.toks.get(p)?;
        if t.text == "var"
            && self.class(p + 1) == Some(TokenClass::Literal)
            && self.adjacent(p, p + 1)
        {
            let name = self.text(p + 1).trim_matches('"').trim();
            return (!name.is_empty()).then(|| (name.to_string(), p + 2));
        }
        if !(word_mark(t) || (t.class == TokenClass::Identifier && !self.keyword[p])) {
            return None;
        }
        let mut name = t.text.clone();
        let mut k = p + 1;
        while self.adjacent(k - 1, k) {
            let t = self.toks[k];
            let joins = word_mark(t)
                || ((word_mark(self.toks[k - 1]) || self.text(k - 1) == "!")
                    && matches!(t.class, TokenClass::Identifier | TokenClass::Literal)
                    && t.text.starts_with(ident_char))
                || t.text == "!";
            if !joins {
                break;
            }
            name.push_str(&t.text);
            k += 1;
        }
        Some((name, k))
    }

    /// The operator name at `p` (`+`, `==`, `<:`, `÷`, `√`), its adjacent
    /// operator tokens joined, and the position after it.
    fn operator(&self, p: usize) -> Option<(String, usize)> {
        let op = |c: usize| {
            self.toks.get(c).is_some_and(|t| match t.class {
                TokenClass::Operator => !matches!(t.text.as_str(), "@" | "?"),
                TokenClass::Punctuation => {
                    matches!(t.text.as_str(), ":" | "\\" | "." | "'")
                        || (!t.text.is_ascii() && !word_mark(t))
                }
                _ => false,
            })
        };
        if !op(p) {
            return None;
        }
        let mut name = self.text(p).to_string();
        let mut k = p + 1;
        while op(k) && self.adjacent(k - 1, k) {
            name.push_str(self.text(k));
            k += 1;
        }
        Some((name, k))
    }

    /// The name of the function declared at `p`, the type it is called on
    /// for `(f::Foo)(x)`, and the position after it and its type parameters.
    fn function_name(&self, p: usize) -> Option<(String, Option<String>, usize)> {
        // `@main(args)`, `(@main)(args)`.
        if self.is_main(p) {
            return Some(("main".into(), None, p + 2));
        }
        if self.text(p) == "(" && self.is_main(p + 1) && self.closes[p] == Some(p + 3) {
            return Some(("main".into(), None, p + 4));
        }
        let mut k = p;
        // `Base.Broadcast.show`, `Base.:+`.
        loop {
            match self.name(k) {
                Some((_, next)) if self.text(next) == "." && self.adjacent(next - 1, next) => {
                    if !self.adjacent(next, next + 1) {
                        return None;
                    }
                    k = next + 1;
                }
                Some((name, next)) => {
                    return Some((name, None, self.after_params(next)));
                }
                None => break,
            }
        }
        let qualified = k > p;
        if qualified && self.text(k) == ":" && self.adjacent(k, k + 1) {
            k += 1;
        }
        if self.text(k) == "(" {
            let close = self.closes[k]?;
            if let Some((name, next)) = self.operator(k + 1).filter(|x| x.1 == close) {
                return Some((name, None, next + 1));
            }
            if qualified || self.text(close + 1) != "(" {
                return None;
            }
            let owner = self.called_type(k + 1, close)?;
            return Some((owner.clone(), Some(owner), close + 1));
        }
        let (name, next) = self.operator(k)?;
        // `:(...)` is a quoted expression.
        (name != ":").then_some((name, None, next))
    }

    /// Whether `@main`, the entry point of a program, is at `p`.
    fn is_main(&self, p: usize) -> bool {
        self.text(p) == "@" && self.adjacent(p, p + 1) && self.text(p + 1) == "main"
    }

    /// The type in `f::Foo{T}`, `::Foo` or `::Type{Foo}`, in `[lo, hi)`.
    fn called_type(&self, lo: usize, hi: usize) -> Option<String> {
        let mut k = lo;
        if let Some((_, next)) = self.name(k) {
            k = next;
        }
        if self.text(k) != ":" || self.text(k + 1) != ":" {
            return None;
        }
        let (mut name, mut next) = self.name(k + 2)?;
        while self.text(next) == "." {
            (name, next) = self.name(next + 1)?;
        }
        if name == "Type" && self.text(next) == "{" {
            let mut k = next + 1;
            while matches!(self.text(k), "<" | ":") {
                k += 1;
            }
            name = self.name(k)?.0;
        }
        (next <= hi).then_some(name)
    }

    /// The position after type parameters `{...}` right after a name.
    fn after_params(&self, p: usize) -> usize {
        if self.text(p) == "{" && self.adjacent(p - 1, p) {
            self.skip(p)
        } else {
            p
        }
    }

    fn function(
        &mut self,
        (name, owner): (String, Option<String>),
        lang: &str,
        inside: Ctx,
        first: usize,
        last: usize,
    ) {
        let kind = if owner.is_some() || inside == Ctx::Struct {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        self.push(name, kind, lang, first, last);
        if let Some(s) = self.out.last_mut() {
            s.owner = owner;
        }
    }

    /// `function f(x) ... end` or `macro m(x) ... end`, its keyword at `p`.
    fn long_form(&mut self, start: usize, p: usize, inside: Ctx) -> usize {
        let lang = self.word(p).to_string();
        let end = self.closes[p];
        let Some((name, owner, next)) = self.function_name(p + 1) else {
            return end.unwrap_or(p) + 1;
        };
        let last = end.unwrap_or_else(|| {
            if self.text(next) == "(" {
                self.skip(next) - 1
            } else {
                next - 1
            }
        });
        self.function((name, owner), &lang, inside, start, last);
        last + 1
    }

    /// `f(x) = ...`, `f(x::T)::T where T = ...` with its name at `p`.
    fn short_form(&mut self, start: usize, p: usize, inside: Ctx) -> Option<usize> {
        let (name, owner, open) = self.function_name(p)?;
        if self.text(open) != "(" || !self.adjacent(open - 1, open) {
            return None;
        }
        let mut k = self.closes[open]? + 1;
        let typed = self.text(k) == ":" && self.text(k + 1) == ":";
        let typed = typed || self.word(k) == "where";
        if typed {
            // The return type and `where` clauses, up to the `=`.
            if k < self.no_assign {
                return None;
            }
            while k < self.toks.len() && !self.assigns(k) {
                if matches!(self.text(k), "," | ";")
                    || self.closes_outer(k)
                    || (self.new_line(k) && !self.goes_on(k - 1))
                {
                    self.no_assign = k;
                    return None;
                }
                k = self.skip(k);
            }
        }
        if k >= self.toks.len() || !self.assigns(k) || self.new_line(k) {
            if typed {
                self.no_assign = k;
            }
            return None;
        }
        let last = self.statement_end(k + 1);
        self.function((name, owner), "function", inside, start, last);
        Some(last + 1)
    }

    /// Whether `k` is an `=` that is not part of `==`, `=>`, `+=`, `<=`, ...
    fn assigns(&self, k: usize) -> bool {
        self.text(k) == "="
            && !(self.adjacent(k, k + 1) && matches!(self.text(k + 1), "=" | ">"))
            && !(self.adjacent(k - 1, k) && self.class(k - 1) == Some(TokenClass::Operator))
    }

    /// Whether the token at `c` is (a part of) an operator.
    fn symbolic(&self, c: usize) -> bool {
        let t = self.toks[c];
        match t.class {
            TokenClass::Operator => t.text != "@",
            TokenClass::Punctuation => {
                matches!(t.text.as_str(), ":" | "\\") || (!t.text.is_ascii() && !word_mark(t))
            }
            _ => false,
        }
    }

    /// Whether the line that ends with the token at `c` goes on on the next:
    /// it ends with a `,`, an operator or an operator-like word.
    fn goes_on(&self, c: usize) -> bool {
        let t = self.toks[c];
        // An operator taken as a symbol (`:+`).
        let quoted = c > 1
            && self.text(c - 1) == ":"
            && self.adjacent(c - 1, c)
            && !self.operand(c - 2)
            && self.text(c - 2) != ":";
        // An operator as the whole value: `const ≥ = >=`.
        let mut first = c;
        while first > 0 && self.adjacent(first - 1, first) && self.symbolic(first - 1) {
            first -= 1;
        }
        let quoted = quoted || (first > 1 && self.assigns(first - 1));
        match t.class {
            TokenClass::Operator => t.text != "@" && !quoted && !self.operand(c),
            TokenClass::Punctuation => match t.text.as_str() {
                "," | ":" => true,
                "\\" => !quoted,
                _ => !t.text.is_ascii() && !word_mark(t) && !quoted,
            },
            // Not the field `x.in`, or the function (`const ∈ = in`).
            TokenClass::Identifier => {
                matches!(t.text.as_str(), "where" | "in" | "isa")
                    && !(c > 0 && self.adjacent(c - 1, c))
                    && !(c > 1 && self.assigns(c - 1))
            }
            _ => false,
        }
    }

    /// The last position of the expression that starts at `c` (`c - 1` if
    /// there is none).
    fn statement_end(&self, c: usize) -> usize {
        let mut k = c;
        while k < self.toks.len() {
            if self.text(k) == ";"
                || self.closes_outer(k)
                || (self.new_line(k) && !self.goes_on(k - 1))
            {
                break;
            }
            k = self.skip(k);
        }
        k - 1
    }

    /// Whether `k`, met on the way through a statement, ends what the
    /// statement is in: a statement never goes past it.
    fn closes_outer(&self, k: usize) -> bool {
        matches!(self.text(k), ")" | "]" | "}")
            || matches!(
                self.word(k),
                "end" | "else" | "elseif" | "catch" | "finally"
            )
    }

    /// `const a = ...` or `const a, b = ...`, its first name at `p`.
    fn constant(&mut self, start: usize, p: usize) -> usize {
        let mut names = Vec::new();
        let mut k = p + usize::from(self.word(p) == "global");
        // `const ≅ = isequal`.
        while let Some((name, next)) = self.name(k).or_else(|| self.operator(k)) {
            // `const Vec{T} = Array{T, 1}`.
            let next = self.after_params(next);
            names.push((name, k, next - 1));
            k = next;
            if self.text(k) != "," {
                break;
            }
            k += 1;
        }
        // A declared type: `const a::Int = 1`.
        if self.text(k) == ":" && self.text(k + 1) == ":" {
            while k < self.toks.len()
                && !self.assigns(k)
                && self.text(k) != ";"
                && !self.closes_outer(k)
                && !(self.new_line(k) && !self.goes_on(k - 1))
            {
                k = self.skip(k);
            }
        }
        if names.is_empty() || !self.assigns(k) {
            return k.max(p);
        }
        let last = self.statement_end(k + 1);
        let n = names.len();
        for (i, (name, a, b)) in names.into_iter().enumerate() {
            let a = if i == 0 { start } else { a };
            let b = if i + 1 == n { last } else { b };
            self.push(name, SymbolKind::Constant, "const", a, b);
        }
        last + 1
    }

    /// `struct T{A} <: B ... end`, its `struct` at `p`: the body is scanned
    /// next.
    fn structure(&mut self, start: usize, p: usize, ctx: &mut Vec<(usize, Ctx)>) -> usize {
        let Some((name, next)) = self.name(p + 1) else {
            return p + 1;
        };
        let last = self.closes[p].unwrap_or(next - 1);
        self.push(name, SymbolKind::Type, "struct", start, last);
        let Some(end) = self.closes[p] else {
            return next;
        };
        ctx.push((end, Ctx::Struct));
        // The type parameters and the supertype `<: M.B{T}`.
        let mut k = self.after_params(next);
        if self.text(k) == "<" && self.text(k + 1) == ":" {
            k += 2;
            while let Some((_, next)) = self.name(k) {
                k = self.after_params(next);
                if self.text(k) != "." {
                    break;
                }
                k += 1;
            }
        }
        self.body = k;
        k
    }

    /// The field of a struct whose name is at `p`: `a`, `a::T`, `a::T = 1`.
    fn field(&mut self, start: usize, p: usize) -> usize {
        let Some((name, next)) = self.name(p) else {
            return self.skip(p).max(start + 1);
        };
        let typed = self.text(next) == ":" && self.text(next + 1) == ":";
        let ends = next >= self.toks.len()
            || self.new_line(next)
            || self.text(next) == ";"
            || self.word(next) == "end";
        if !(typed || ends || self.assigns(next)) {
            return next;
        }
        let last = self.statement_end(next).max(next - 1);
        self.push(name, SymbolKind::Variable, "field", start, last);
        last + 1
    }

    /// `@enum T a b = 1`, `@enum T::UInt8 begin a; b end` or
    /// `@enum(T, a, b)`, what follows the macro's name at `p`.
    fn enumeration(&mut self, start: usize, p: usize) -> usize {
        let call = self.text(p) == "(" && self.adjacent(p - 1, p);
        let (mut k, hi) = if call {
            (p + 1, self.skip(p) - 1)
        } else {
            (p, self.statement_end(p) + 1)
        };
        let last = if call { hi } else { hi - 1 };
        let Some((name, next)) = self.name(k).filter(|x| x.1 <= hi) else {
            return last.max(start) + 1;
        };
        self.push(name, SymbolKind::Type, "enum", start, last);
        k = next;
        if self.text(k) == ":" && self.text(k + 1) == ":" {
            k += 3;
            while k + 1 < hi && self.text(k) == "." {
                k += 2;
            }
        }
        let mut hi = hi;
        if k < hi && self.word(k) == "begin" {
            hi = self.closes[k].unwrap_or(hi).min(hi);
            k += 1;
        }
        while k < hi {
            let Some((name, next)) = self.name(k).filter(|x| x.1 <= hi) else {
                k += 1;
                continue;
            };
            let mut e = next;
            if e < hi && self.assigns(e) {
                // The value: tokens without a space between them.
                e += 1;
                while e < hi {
                    let after = self.skip(e).min(hi);
                    let more = after < hi && self.adjacent(after - 1, after);
                    e = after;
                    if !more || matches!(self.text(e), "," | ";") {
                        break;
                    }
                }
            }
            self.push(name, SymbolKind::Constant, "enum_value", k, e - 1);
            k = e;
        }
        last + 1
    }
}

#[cfg(test)]
mod tests;
