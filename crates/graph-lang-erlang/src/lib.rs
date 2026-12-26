//! Erlang extractor (`.erl`, `.hrl`, `.escript`): a token-stream scanner,
//! not a parser.
//!
//! Tokens come from the shared tokenizer, except comments, strings, sigils,
//! characters, quoted atoms and numbers, which [`lex`] finds first. A file is
//! a list of forms, each ended by a full stop: a `.` before white space, a
//! comment or the end of the file. Nothing in a form is looked for past its
//! full stop, so an unbalanced macro body (`-define(X, case Y of).`) spoils
//! nothing after it, and the blocks of a function body need no matching.
//!
//! | Erlang | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `-module(m).` (to the end of the file) | Type | `module` |
//! | `f(X) -> ...; f(Y) -> ... .`, all clauses of one name and arity | Method (Function in a file without `-module`) | `function` |
//! | `-callback f(X) -> T.` | Method (Function) | `callback` |
//! | `-record(r, {...}).` | Type | `record` |
//! | a field of a record | Variable | `field` |
//! | `-type t() :: ...` / `-opaque` / `-nominal` | Type | the keyword |
//! | `-define(M, ...)` / `-define(M(X), ...)` | Constant / Function | `define` |
//! | `-behaviour(b).` / `-behavior(b).` | Other | `behaviour` |
//!
//! A module is a Type, as in the Elixir extractor: it is where functions
//! live, so the `class` search grain rolls a function up to it. A function is
//! named without its arity; functions of the same name and another arity, or
//! in another branch of an `-ifdef`, are symbols of their own. Quoted atoms
//! are named without their quotes, a name that is a macro (`-record(?R,
//! ...)`) is named `?R`.
//!
//! A symbol spans from the `-` of its attribute or the name of its first
//! clause to its full stop. The `-spec` of the same name and arity directly
//! before a function (a `-doc` may stand between them) is part of its span,
//! as signatures are in the Haskell extractor.
//!
//! An unterminated string, quoted atom or sigil sets `has_errors`, and the
//! file then gets tokens only; anything else that is odd only costs the
//! symbols of its form.
//!
//! Known limits: a function whose name is a macro (`?F(X) -> ...`) is not a
//! symbol, nor are functions a macro or a parse transform makes. A `-spec`
//! that does not stand directly before its function is no symbol.
use graph_core::scan::{code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;

pub struct ErlangExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` and `/*` not comments.
pub const ERLANG_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "module",
    "function",
    "callback",
    "record",
    "field",
    "type",
    "opaque",
    "nominal",
    "define",
    "behaviour",
];

/// Erlang's reserved words. `maybe` and `else` are reserved only where the
/// `maybe` feature is on, and names elsewhere, so they stay identifiers.
const KEYWORDS: &[&str] = &[
    "after", "and", "andalso", "band", "begin", "bnot", "bor", "bsl", "bsr", "bxor", "case",
    "catch", "div", "end", "fun", "if", "not", "of", "or", "orelse", "receive", "rem", "try",
    "when", "xor",
];

impl Extractor for ErlangExtractor {
    fn language(&self) -> &str {
        "erlang"
    }

    fn extensions(&self) -> &[&str] {
        &["erl", "hrl", "escript"]
    }

    fn version(&self) -> String {
        format!("erlang-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        // Not a quoted atom (`'end'`), a macro (`?if`) or a record (`#if`).
        mark_keywords(&mut tokens, KEYWORDS, |t, i| {
            i > 0
                && matches!(t[i - 1].text.as_str(), "'" | "?" | "#")
                && t[i - 1].span.end == t[i].span.start
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// Symbols in Erlang tokens (as produced by [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let mut s = Scanner {
        toks: code.iter().map(|&i| &tokens[i]).collect(),
        closes: vec![None; code.len()],
        module: false,
        named: false,
        spec: None,
        out: Vec::new(),
    };
    let mut forms = Vec::new();
    let mut lo = 0;
    // Length of the run of dots that ends at the current token.
    let mut dots = 0;
    for (c, &i) in code.iter().enumerate() {
        if s.text(c) != "." {
            dots = 0;
            continue;
        }
        dots = if c > 0 && s.adjacent(c - 1, c) {
            dots + 1
        } else {
            1
        };
        // `...` and `..` are operators, so of a run the last dot is left
        // only after a multiple of three.
        let stop = dots % 3 == 1
            && tokens.get(i + 1).is_none_or(|t| {
                t.class == TokenClass::Comment || t.span.start > tokens[i].span.end
            });
        if stop {
            forms.push((lo, c));
            lo = c + 1;
        }
    }
    if lo < s.toks.len() {
        // The last form has no full stop.
        forms.push((lo, s.toks.len() - 1));
    }
    s.module = forms
        .iter()
        .any(|&(lo, hi)| lo + 3 < hi && s.text(lo) == "-" && s.text(lo + 1) == "module");
    for (lo, hi) in forms {
        s.brackets(lo, hi);
        s.form(lo, hi);
    }
    s.out
}

struct Scanner<'a> {
    /// Code tokens (comments dropped).
    toks: Vec<&'a TokenDecl>,
    /// The closer of each bracket that has one in its form.
    closes: Vec<Option<usize>>,
    /// Whether the file has a `-module`.
    module: bool,
    /// Whether its symbol is made.
    named: bool,
    /// Name, arity and start of the `-spec` before the current form.
    spec: Option<(String, usize, usize)>,
    out: Vec<SymbolDecl>,
}

impl Scanner<'_> {
    /// The text at `c`, or `""` past the end.
    fn text(&self, c: usize) -> &str {
        self.toks.get(c).map_or("", |t| &t.text)
    }

    /// Whether `b` starts where `a` ends.
    fn adjacent(&self, a: usize, b: usize) -> bool {
        b < self.toks.len() && self.toks[a].span.end == self.toks[b].span.start
    }

    /// Whether the operator `op`, of two characters, is at `c`.
    fn op(&self, c: usize, op: &str) -> bool {
        self.text(c) == &op[..1] && self.text(c + 1) == &op[1..] && self.adjacent(c, c + 1)
    }

    /// Matches the brackets of the form `[lo, hi]`, `<<` and `>>` too. A
    /// closer without an opener is ignored; one that skips openers leaves
    /// them unmatched.
    fn brackets(&mut self, lo: usize, hi: usize) {
        let mut open: Vec<(u8, usize)> = Vec::new();
        let mut count = [0usize; 128];
        let mut c = lo;
        while c <= hi {
            let at = c;
            c += 1;
            let (kind, opens) = match self.text(at) {
                "(" => (b'(', true),
                "[" => (b'[', true),
                "{" => (b'{', true),
                ")" => (b'(', false),
                "]" => (b'[', false),
                "}" => (b'{', false),
                "<" if self.op(at, "<<") => (b'<', true),
                ">" if self.op(at, ">>") => (b'<', false),
                _ => continue,
            };
            if kind == b'<' {
                c += 1;
            }
            if opens {
                open.push((kind, at));
                count[kind as usize] += 1;
                continue;
            }
            if count[kind as usize] == 0 {
                continue;
            }
            while let Some((b, o)) = open.pop() {
                count[b as usize] -= 1;
                if b == kind {
                    self.closes[o] = Some(c - 1);
                    break;
                }
            }
        }
    }

    /// The atom at `c` (without its quotes) and the position after it.
    fn atom(&self, c: usize) -> Option<(String, usize)> {
        if self.text(c) == "'" {
            return Some((self.text(c + 1).to_string(), c + 3));
        }
        let t = self.toks.get(c)?;
        if t.class != TokenClass::Identifier {
            return None;
        }
        let quoted = t.text.strip_prefix('\'').and_then(|s| s.strip_suffix('\''));
        let name = quoted.unwrap_or(&t.text).trim();
        // A variable or a reserved word is no atom, `''` no name.
        let atom = quoted.is_some()
            || !(t.text.starts_with(|c: char| c == '_' || c.is_uppercase())
                || KEYWORDS.contains(&t.text.as_str()));
        (atom && !name.is_empty()).then(|| (name.to_string(), c + 1))
    }

    /// The atom or macro (`?R`) at `c`, as a name.
    fn name(&self, c: usize) -> Option<(String, usize)> {
        if self.text(c) == "?" && self.word(c + 1) {
            return Some((format!("?{}", self.text(c + 1)), c + 2));
        }
        self.atom(c)
    }

    /// Whether an unquoted word is at `c`.
    fn word(&self, c: usize) -> bool {
        self.toks
            .get(c)
            .is_some_and(|t| t.class == TokenClass::Identifier && !t.text.starts_with('\''))
            && !(c > 0 && self.text(c - 1) == "'" && self.adjacent(c - 1, c))
    }

    /// The number of parts between the bracket at `open` and its closer.
    fn arity(&self, open: usize, close: usize) -> usize {
        if close == open + 1 {
            return 0;
        }
        let mut n = 1;
        let mut c = open + 1;
        while c < close {
            n += usize::from(self.text(c) == ",");
            c = self.closes[c].unwrap_or(c) + 1;
        }
        n
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang_kind: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl::new(
            name,
            kind,
            Some(lang_kind.to_string()),
            span_between(&self.toks[first].span, &self.toks[last].span),
        ));
    }

    /// Function, or Method in a module.
    fn callable(&self) -> SymbolKind {
        if self.module {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        }
    }

    /// Records what the form `[lo, hi]` declares.
    fn form(&mut self, lo: usize, hi: usize) {
        let spec = self.spec.take();
        if self.text(lo) != "-" {
            self.function(lo, hi, spec);
            return;
        }
        let kw = self.text(lo + 1).to_string();
        // The attribute's argument, in parentheses or (`-type t() :: ...`) not.
        let paren = self.text(lo + 2) == "(";
        let arg = lo + 2 + usize::from(paren);
        match kw.as_str() {
            "doc" => self.spec = spec,
            "module" if paren => {
                let Some((mut name, mut c)) = self.name(arg) else {
                    return;
                };
                // The packages of old: `-module(a.b).`
                while self.text(c) == "." && c < hi {
                    let Some((part, next)) = self.atom(c + 1) else {
                        break;
                    };
                    name.push('.');
                    name.push_str(&part);
                    c = next;
                }
                // One module a file; it runs to the end.
                if !self.named {
                    self.named = true;
                    self.push(name, SymbolKind::Type, "module", lo, self.toks.len() - 1);
                }
            }
            "behaviour" | "behavior" if paren => {
                if let Some((name, _)) = self.atom(arg) {
                    self.push(name, SymbolKind::Other, "behaviour", lo, hi);
                }
            }
            "record" if paren => {
                let Some((name, c)) = self.name(arg) else {
                    return;
                };
                self.push(name, SymbolKind::Type, "record", lo, hi);
                if self.text(c) == "," && self.text(c + 1) == "{" {
                    if let Some(close) = self.closes[c + 1] {
                        self.fields(c + 2, close);
                    }
                }
            }
            "define" if paren => {
                let quoted = self.atom(arg);
                let (name, c) = match quoted {
                    Some(x) => x,
                    None if self.word(arg) => (self.text(arg).to_string(), arg + 1),
                    None => return,
                };
                let kind = if self.text(c) == "(" {
                    SymbolKind::Function
                } else {
                    SymbolKind::Constant
                };
                self.push(name, kind, "define", lo, hi);
            }
            "type" | "opaque" | "nominal" => {
                if let Some((name, c)) = self.name(arg) {
                    if self.text(c) == "(" {
                        self.push(name, SymbolKind::Type, &kw, lo, hi);
                    }
                }
            }
            "callback" | "spec" => {
                let Some((mut name, mut c)) = self.name(arg) else {
                    return;
                };
                // `-spec m:f(X) -> ...`
                if self.text(c) == ":" {
                    let Some(x) = self.name(c + 1) else { return };
                    (name, c) = x;
                }
                if self.text(c) != "(" {
                    return;
                }
                if kw == "callback" {
                    self.push(name, self.callable(), "callback", lo, hi);
                } else if let Some(close) = self.closes[c] {
                    self.spec = Some((name, self.arity(c, close), lo));
                }
            }
            _ => {}
        }
    }

    /// The function whose clauses are the form `[lo, hi]`, if it is one.
    fn function(&mut self, lo: usize, hi: usize, spec: Option<(String, usize, usize)>) {
        let mut at = lo;
        // Macros before the first clause, or for whole clauses:
        // `?NIF_STUB f(X) -> ...`, `?CLAUSE(a); f(X) -> ...`.
        while self.text(at) == "?" && self.word(at + 1) && at < hi {
            at += 2;
            if self.text(at) == "(" {
                at = self.closes[at].unwrap_or(at) + 1;
            }
            at += usize::from(self.text(at) == ";");
        }
        let Some((name, open)) = self.atom(at) else {
            return;
        };
        if self.text(open) != "(" {
            return;
        }
        let Some(close) = self.closes[open] else {
            return;
        };
        if !(self.op(close + 1, "->") || matches!(self.text(close + 1), "when" | "?")) {
            return;
        }
        let first = match spec {
            Some((n, arity, at)) if n == name && arity == self.arity(open, close) => at,
            _ => lo,
        };
        self.push(name, self.callable(), "function", first, hi);
    }

    /// The fields of a record, whose braces hold `[lo, hi)`. A default may
    /// hold a block (`fun(X) -> a, b end`), whose commas end no field.
    fn fields(&mut self, lo: usize, hi: usize) {
        let mut c = lo;
        while c < hi {
            let first = c;
            let mut blocks = 0usize;
            while c < hi && (self.text(c) != "," || blocks > 0) {
                if self.word(c) && !(c > 0 && self.text(c - 1) == "?") {
                    match self.text(c) {
                        "begin" | "case" | "if" | "receive" | "try" => blocks += 1,
                        "fun" if self.fun_block(c) => blocks += 1,
                        "maybe" if self.maybe_block(c) => blocks += 1,
                        "end" => blocks = blocks.saturating_sub(1),
                        _ => {}
                    }
                }
                c = self.closes[c].filter(|&x| x < hi).unwrap_or(c) + 1;
            }
            let last = c - 1;
            c += 1;
            let Some((name, next)) = self.atom(first) else {
                continue;
            };
            if last >= first && (next > last || self.text(next) == "=" || self.op(next, "::")) {
                self.push(name, SymbolKind::Variable, "field", first, last);
            }
        }
    }

    /// Whether the `maybe` at `c` opens a block: an expression follows. It is
    /// a name before anything else, right before a `(` (`maybe(X)`) and after
    /// a `#` (`#maybe{}`).
    fn maybe_block(&self, c: usize) -> bool {
        const AFTER_A_VALUE: &[&str] = &[
            "after", "and", "andalso", "band", "bor", "bsl", "bsr", "bxor", "div", "else", "end",
            "of", "or", "orelse", "rem", "when", "xor",
        ];
        if c > 0 && self.text(c - 1) == "#" {
            return false;
        }
        let next = c + 1;
        match self.text(next) {
            // `'ok'` is three tokens, `'a b'` one.
            "{" | "[" | "#" | "'" => true,
            "(" => !self.adjacent(c, next),
            "-" => !self.op(next, "->") && !self.op(next, "--"),
            "+" => !self.op(next, "++"),
            "?" => !self.op(next, "?="),
            "<" => self.op(next, "<<"),
            word => self.toks.get(next).is_some_and(|t| match t.class {
                TokenClass::Identifier | TokenClass::Keyword => !AFTER_A_VALUE.contains(&word),
                class => class == TokenClass::Literal,
            }),
        }
    }

    /// Whether the `fun` at `c` has clauses and an `end`, unlike `fun f/1`
    /// and the type `fun((A) -> B)`.
    fn fun_block(&self, c: usize) -> bool {
        let open = c + 1 + usize::from(self.text(c + 1) != "(");
        self.text(open) == "("
            && self.closes[open].is_some_and(|x| self.op(x + 1, "->") || self.text(x + 1) == "when")
    }
}

#[cfg(test)]
mod tests;
