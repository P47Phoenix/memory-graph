//! Perl extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer (default dialect, `//` and `/*`
//! not comments), except the forms [`lex`] finds first: strings,
//! quote-like operators, regexes, heredocs, formats, prototypes,
//! variables, POD and comments. Blocks are braces, matched with
//! `graph_core::scan::close_table`.
//!
//! | Perl | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `package Foo;` (to the next `package` at its level, the enclosing `}` or the end) / `package Foo { ... }` | Type | `package` |
//! | `sub name { ... }` in a package, or `sub Foo::name` (Function outside) | Method | `sub` |
//! | `use constant NAME => ...;`, each key of `use constant { A => 1, ... }` | Constant | `constant` |
//! | `our $x`, `our @x`, `our %x` (each of `our ($a, @b)`) | Variable | `our` |
//!
//! A package is a Type, so `--grain class` rolls a sub up to it; a sub is
//! named by its last segment (`bar` for `sub Foo::Bar::bar`) and carries
//! the qualifier (`Foo::Bar`) as its owner hint. A package is named as
//! written (`Foo::Bar`); an `our` variable with its sigil (`$VERSION`).
//!
//! A sub spans from `sub` through the `}` of its body (prototypes,
//! signatures and attributes in between); a forward declaration (`sub f;`)
//! and an anonymous sub are not symbols. Sub bodies are not scanned; any
//! other block (bare blocks, `BEGIN`, `if`, ...) is, so a sub or package
//! inside one is found (a statement `package` there ends at the block's
//! `}`). Bodies nested more than [`MAX_DEPTH`] deep are not scanned. Only a
//! quoted heredoc without its terminator sets `has_errors`; the lexer backs
//! off from every other form it cannot close.
//!
//! Known limits: Perl 5.38 `class`/`method`/`field` and Moose `has` are
//! not symbols; `my` variables and `local` are not symbols.
use graph_core::scan::{close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;

pub struct PerlExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` (defined-or) and `/*` not comments.
pub const PERL_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &["package", "sub", "constant", "our"];

/// Perl's keywords and named operators classed `keyword`.
const KEYWORDS: &[&str] = &[
    "BEGIN",
    "END",
    "INIT",
    "CHECK",
    "UNITCHECK",
    "__DATA__",
    "__END__",
    "__FILE__",
    "__LINE__",
    "__PACKAGE__",
    "__SUB__",
    "and",
    "cmp",
    "continue",
    "default",
    "do",
    "else",
    "elsif",
    "eq",
    "eval",
    "for",
    "foreach",
    "ge",
    "given",
    "goto",
    "gt",
    "if",
    "last",
    "le",
    "local",
    "lt",
    "my",
    "ne",
    "next",
    "no",
    "not",
    "or",
    "our",
    "package",
    "redo",
    "require",
    "return",
    "state",
    "sub",
    "unless",
    "until",
    "use",
    "when",
    "while",
    "x",
    "xor",
];

/// Nesting depth past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

/// Tokens (a bracketed group counts as one) a sub's header may take
/// between its name and its body.
const HEADER: usize = 64;

impl Extractor for PerlExtractor {
    fn language(&self) -> &str {
        "perl"
    }

    fn extensions(&self) -> &[&str] {
        &["pl", "pm"]
    }

    fn version(&self) -> String {
        format!("perl-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors, fused) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens, &fused)
        };
        // A variable's name (`$sub`, `@if`) is no keyword.
        let named = sigiled(&tokens, &fused);
        // A word after `->` is a method, one before `=>` or alone in `{}`
        // a hash key.
        mark_keywords(&mut tokens, KEYWORDS, |t, i| {
            let adj = |a: &TokenDecl, b: &TokenDecl| a.span.end == b.span.start;
            let after_arrow =
                i > 1 && t[i - 1].text == ">" && t[i - 2].text == "-" && adj(&t[i - 2], &t[i - 1]);
            let before_fat = t
                .get(i + 2)
                .is_some_and(|g| t[i + 1].text == "=" && g.text == ">" && adj(&t[i + 1], g));
            let key = i > 0 && t[i - 1].text == "{" && t.get(i + 1).is_some_and(|n| n.text == "}");
            named[i] || after_arrow || before_fat || key
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// Symbols in Perl tokens and named variables (as produced by
/// [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl], fused: &[lex::Fused]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let toks = fuse(tokens, &code, fused);
    let mut s = Scanner {
        closes: close_table(&toks),
        toks: &toks,
        out: Vec::new(),
        depth: 0,
    };
    s.body(0, toks.len(), false);
    s.out
}

/// For every token, whether it is the name (or suffix) of a named variable:
/// it starts inside one of `fused`, after its first byte.
fn sigiled(tokens: &[TokenDecl], fused: &[lex::Fused]) -> Vec<bool> {
    let mut f = 0;
    tokens
        .iter()
        .map(|t| {
            let s = t.span.start as usize;
            while f < fused.len() && fused[f].1 <= s {
                f += 1;
            }
            fused.get(f).is_some_and(|r| r.0 < s)
        })
        .collect()
}

/// The code tokens (`code`) with each named variable in `fused` merged back
/// into one token of its recorded class (`$x`, `@Foo::x`), so the
/// scanner reads them whole; its span covers whole output tokens.
fn fuse(tokens: &[TokenDecl], code: &[usize], fused: &[lex::Fused]) -> Vec<TokenDecl> {
    let mut out = Vec::with_capacity(code.len());
    let mut f = 0;
    let mut k = 0;
    while k < code.len() {
        let t = &tokens[code[k]];
        let s = t.span.start as usize;
        while f < fused.len() && fused[f].0 < s {
            f += 1;
        }
        match fused.get(f) {
            Some(&(a, e, class)) if a == s => {
                let mut j = k + 1;
                let mut text = t.text.clone();
                while j < code.len()
                    && tokens[code[j]].span.end as usize <= e
                    && tokens[code[j - 1]].span.end == tokens[code[j]].span.start
                {
                    text.push_str(&tokens[code[j]].text);
                    j += 1;
                }
                let last = &tokens[code[j - 1]].span;
                out.push(TokenDecl {
                    text,
                    class,
                    span: span_between(&t.span, last),
                });
                f += 1;
                k = j;
            }
            _ => {
                out.push(t.clone());
                k += 1;
            }
        }
    }
    out
}

struct Scanner<'a> {
    toks: &'a [TokenDecl],
    closes: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    depth: usize,
}

impl<'a> Scanner<'a> {
    fn text(&self, c: usize) -> &'a str {
        &self.toks[c].text
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        self.toks[a].span.end == self.toks[b].span.start
    }

    fn is_word(&self, c: usize) -> bool {
        self.toks[c].class == TokenClass::Identifier
            && self
                .text(c)
                .starts_with(|ch: char| ch.is_alphabetic() || ch == '_')
    }

    fn push(
        &mut self,
        name: String,
        kind: SymbolKind,
        lang: &str,
        first: usize,
        last: usize,
        owner: Option<String>,
    ) {
        self.out.push(SymbolDecl {
            name,
            kind,
            lang_kind: Some(lang.to_string()),
            span: span_between(&self.toks[first].span, &self.toks[last].span),
            owner,
        });
    }

    fn close(&self, c: usize, hi: usize) -> Option<usize> {
        self.closes[c].filter(|&x| x < hi)
    }

    fn stmt_start(&self, c: usize, lo: usize) -> bool {
        c == lo || matches!(self.text(c - 1), ";" | "{" | "}")
    }

    /// `Foo::Bar::baz` from `k` (adjacent words and `::`): the name and its
    /// last position.
    fn qualified(&self, k: usize, hi: usize) -> Option<(String, usize)> {
        if k >= hi || !self.is_word(k) {
            return None;
        }
        let mut name = self.text(k).to_string();
        let mut last = k;
        while last + 3 < hi
            && self.text(last + 1) == ":"
            && self.text(last + 2) == ":"
            && self.adjacent(last, last + 1)
            && self.adjacent(last + 1, last + 2)
            && self.adjacent(last + 2, last + 3)
            && self.is_word(last + 3)
        {
            name.push_str("::");
            name.push_str(self.text(last + 3));
            last += 3;
        }
        Some((name, last))
    }

    /// The `;` (or the token before `hi`) ending the statement from `c`,
    /// groups skipped: its position, and whether it is a `;`.
    fn stmt_end(&self, c: usize, hi: usize) -> (usize, bool) {
        let mut k = c;
        while k < hi {
            match self.text(k) {
                ";" => return (k, true),
                "(" | "[" | "{" => match self.close(k, hi) {
                    Some(x) => k = x + 1,
                    None => k += 1,
                },
                ")" | "]" | "}" => return (k, false),
                _ => k += 1,
            }
        }
        (hi, false)
    }

    fn body(&mut self, lo: usize, hi: usize, in_package: bool) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, in_package);
        self.depth -= 1;
    }

    /// Declarations in code positions `[lo, hi)`.
    fn body_inner(&mut self, lo: usize, hi: usize, in_package: bool) {
        let mut c = lo;
        while c < hi {
            let start = self.stmt_start(c, lo);
            let t = self.text(c);
            if start && t == "package" && self.toks[c].class == TokenClass::Identifier {
                if let Some(next) = self.package(c, hi) {
                    c = next;
                    continue;
                }
            }
            if t == "sub" && self.toks[c].class == TokenClass::Identifier && !self.after_arrow(c) {
                if let Some(next) = self.sub(c, hi, in_package) {
                    c = next;
                    continue;
                }
            }
            if start && t == "use" && c + 1 < hi && self.text(c + 1) == "constant" {
                if let Some(next) = self.constant(c, hi) {
                    c = next;
                    continue;
                }
            }
            if start && t == "our" {
                if let Some(next) = self.our(c, hi) {
                    c = next;
                    continue;
                }
            }
            if t == "{" {
                // A block (or hash): scanned in its own range, so a
                // statement `package` inside ends at its `}`.
                if let Some(close) = self.close(c, hi) {
                    self.body(c + 1, close, in_package);
                    c = close + 1;
                    continue;
                }
            }
            c += 1;
        }
    }

    fn after_arrow(&self, c: usize) -> bool {
        c > 1 && self.text(c - 1) == ">" && self.text(c - 2) == "-" && self.adjacent(c - 2, c - 1)
    }

    /// `package NAME [VERSION] ;` or `package NAME [VERSION] { ... }` at
    /// `c`; returns where to go on.
    fn package(&mut self, c: usize, hi: usize) -> Option<usize> {
        let (name, last) = self.qualified(c + 1, hi)?;
        let mut k = last + 1;
        // A version: `1.23`, `v1.2.3`.
        while k < hi && !matches!(self.text(k), ";" | "{") && k <= last + 6 {
            k += 1;
        }
        if k >= hi {
            return None;
        }
        if self.text(k) == "{" {
            let close = self.close(k, hi)?;
            self.push(name, SymbolKind::Type, "package", c, close, None);
            self.body(k + 1, close, true);
            return Some(close + 1);
        }
        if self.text(k) != ";" {
            return None;
        }
        // To the next statement `package` at this level.
        let mut e = k + 1;
        while e < hi {
            if self.text(e) == "package"
                && self.stmt_start(e, k + 1)
                && self.qualified(e + 1, hi).is_some()
            {
                break;
            }
            e = match self.text(e) {
                "(" | "[" | "{" => self.close(e, hi).map_or(e + 1, |x| x + 1),
                _ => e + 1,
            };
        }
        let last = (e - 1).max(k);
        self.push(name, SymbolKind::Type, "package", c, last, None);
        self.body(k + 1, e, true);
        Some(e)
    }

    /// `sub NAME ... { ... }` at `c`; returns where to go on, or `None` for
    /// an anonymous sub or a forward declaration.
    fn sub(&mut self, c: usize, hi: usize, in_package: bool) -> Option<usize> {
        let (full, last) = self.qualified(c + 1, hi)?;
        // Prototype or signature, attributes: up to the body's `{`, within
        // `HEADER` steps (a group is one), so a run of `sub`s without bodies
        // stays linear.
        let mut k = last + 1;
        let mut steps = 0;
        while k < hi {
            steps += 1;
            if steps > HEADER {
                return None;
            }
            match self.text(k) {
                "{" => break,
                ";" | "}" => return None,
                "(" | "[" => k = self.close(k, hi)? + 1,
                _ => k += 1,
            }
        }
        if k >= hi {
            return None;
        }
        let close = self.close(k, hi)?;
        let (owner, name) = match full.rsplit_once("::") {
            Some((o, n)) if !o.is_empty() && !n.is_empty() => (Some(o.to_string()), n.to_string()),
            _ => (None, full),
        };
        let kind = if in_package || owner.is_some() {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        self.push(name, kind, "sub", c, close, owner);
        Some(close + 1)
    }

    /// `use constant NAME => ...;` or `use constant { A => 1, ... };` at `c`.
    fn constant(&mut self, c: usize, hi: usize) -> Option<usize> {
        let k = c + 2;
        if k >= hi {
            return None;
        }
        // Checked before the statement's end is looked for, so that a run
        // of `use constant` that are not declarations stays linear.
        let close = if self.text(k) == "{" {
            Some(self.close(k, hi)?)
        } else {
            self.key_name(k)?;
            None
        };
        let (end, semi) = self.stmt_end(k, hi);
        let next = if semi { end + 1 } else { end };
        let last = end.saturating_sub(1).max(k);
        if let Some(close) = close {
            let mut p = k + 1;
            while p < close {
                // A key: a word or string followed by `=>` or `,`.
                let mut q = p;
                while q < close && self.text(q) != "," {
                    q = match self.text(q) {
                        "(" | "[" | "{" => self.close(q, close).map_or(q + 1, |x| x + 1),
                        _ => q + 1,
                    };
                }
                if let Some(name) = self.key_name(p) {
                    let value_end = q.saturating_sub(1).max(p);
                    self.push(name, SymbolKind::Constant, "constant", p, value_end, None);
                }
                p = q + 1;
            }
            return Some(next);
        }
        let name = self.key_name(k)?;
        self.push(name, SymbolKind::Constant, "constant", c, last, None);
        Some(next)
    }

    /// The constant name at `p`: a bareword or a quoted string, followed by
    /// `=>` or `,`.
    fn key_name(&self, p: usize) -> Option<String> {
        let t = &self.toks[p];
        let name = if self.is_word(p) {
            t.text.clone()
        } else if t.class == TokenClass::Literal {
            let s = t.text.as_str();
            let inner = s
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .or_else(|| s.strip_prefix('"').and_then(|s| s.strip_suffix('"')))?;
            if inner.is_empty() || !inner.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return None;
            }
            inner.to_string()
        } else {
            return None;
        };
        let n = self.toks.get(p + 1)?;
        (n.text == "," || n.text == "=").then_some(name)
    }

    /// `our $x ...;` / `our ($a, @b) ...;` at `c`.
    fn our(&mut self, c: usize, hi: usize) -> Option<usize> {
        let k = c + 1;
        if k >= hi {
            return None;
        }
        let var = |s: &Self, j: usize| {
            s.toks[j].class == TokenClass::Identifier && s.text(j).starts_with(['$', '@', '%'])
        };
        if !var(self, k) && self.text(k) != "(" {
            return None;
        }
        let (end, semi) = self.stmt_end(k, hi);
        let next = if semi { end + 1 } else { end };
        if var(self, k) {
            let last = end.saturating_sub(1).max(k);
            let name = self.text(k).to_string();
            self.push(name, SymbolKind::Variable, "our", c, last, None);
            return Some(next);
        }
        if self.text(k) == "(" {
            let close = self.close(k, hi)?;
            for j in k + 1..close {
                if var(self, j) {
                    let name = self.text(j).to_string();
                    self.push(name, SymbolKind::Variable, "our", j, j, None);
                }
            }
            return Some(next);
        }
        None
    }
}

#[cfg(test)]
mod tests;
