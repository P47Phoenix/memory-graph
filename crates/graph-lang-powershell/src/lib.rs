//! PowerShell extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer (default dialect, `//` and `/*`
//! not comments), except the forms [`lex`] finds first: strings (with
//! their `$(...)` subexpressions), here-strings, comments, braced and
//! nameless variables, backticks and stop-parsing lines. Blocks are
//! braces, matched here (parentheses and square brackets are matched on
//! their own, so an unbalanced one never unbalances the braces).
//!
//! | PowerShell | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `function Verb-Noun { ... }`, `function Name(...) { ... }` | Function | `function` |
//! | `filter Name { ... }` | Function | `filter` |
//! | `workflow Name { ... }` | Function | `workflow` |
//! | `configuration Name { ... }` | Function | `configuration` |
//! | `class Name [: Base] { ... }` | Type | `class` |
//! | `enum Name { ... }` | Type | `enum` |
//! | a label of an enum | Constant | `enum_member` |
//! | a method of a class | Method | `method` |
//! | a constructor (a method named as its class) | Method | `constructor` |
//! | a property of a class (`[int] $Count`, `hidden static $x = 1`) | Variable | `property` |
//!
//! Keywords are matched in any case. A function is named as written
//! (`Get-Item`, `Test.Thing`), without a scope prefix: `function
//! global:Reset-All` is `Reset-All` (also `script:`, `local:`,
//! `private:`). A property is named without its `$`. A declaration spans
//! from its keyword (a class or enum: from its first attribute, `[Flags()]
//! enum`; a class member: from its first attribute, type or modifier)
//! through the `}` of its body (a property or enum label: through
//! the last token of its statement).
//!
//! Every block is scanned, so a function nested in a function, a script
//! block (`Describe 'x' { ... }`), an `if` or a method body is found.
//! Blocks nested more than [`MAX_DEPTH`] deep are not scanned. Unbalanced
//! brackets do not set `has_errors` (a declaration whose body does not
//! close is no symbol); only a here-string without its closing line does,
//! and the file then gets tokens only.
//!
//! Known limits: the keys of a data file's hashtable (`.psd1`) are not
//! symbols (every module manifest has the same ones); variables, `param`
//! blocks, DSC `Node` and resource blocks and Pester `Describe` / `It`
//! blocks are not symbols; a `function` keyword must start a statement (a
//! line, or after `;`, `{`, `}` or a `param(...)` block) and have its name
//! on the same line; a `#` inside a function name is part of it
//! (`Get-Hash#Not`), as are the en dash, em dash and horizontal bar that
//! PowerShell reads as `-`; a name written with a backtick
//! escape (``function a`u{2195}``) is not read (no symbol); a bracket
//! escaped by a backtick (`` `{ ``) is text, not a block.
use graph_core::scan::{mark_keywords_ignore_case, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;

pub struct PowerShellExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` and `/*` not comments.
pub const POWERSHELL_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "function",
    "filter",
    "workflow",
    "configuration",
    "class",
    "enum",
    "enum_member",
    "method",
    "constructor",
    "property",
];

/// PowerShell's keywords (matched in any case).
const KEYWORDS: &[&str] = &[
    "begin",
    "break",
    "catch",
    "class",
    "clean",
    "configuration",
    "continue",
    "data",
    "define",
    "do",
    "dynamicparam",
    "else",
    "elseif",
    "end",
    "enum",
    "exit",
    "filter",
    "finally",
    "for",
    "foreach",
    "from",
    "function",
    "hidden",
    "if",
    "in",
    "param",
    "process",
    "return",
    "static",
    "switch",
    "throw",
    "trap",
    "try",
    "until",
    "using",
    "var",
    "while",
    "workflow",
];

/// Nesting depth past which blocks are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

/// Tokens a function's name, or a class's or enum's header after its
/// name, may take.
const HEADER: usize = 64;

/// Scope prefixes of a function name, not part of the name.
const SCOPES: &[&str] = &["global:", "script:", "local:", "private:"];

impl Extractor for PowerShellExtractor {
    fn language(&self) -> &str {
        "powershell"
    }

    fn extensions(&self) -> &[&str] {
        &["ps1", "psm1", "psd1"]
    }

    fn version(&self) -> String {
        format!("powershell-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(source, &tokens)
        };
        // A variable (`$function`), member (`.End`), parameter or operator
        // (`-Process`, `-in`), part of a command name (`ForEach-Object`,
        // `Start-Process`), drive or label (`function:`, `:loop`) or
        // hashtable key (`End = 1`) is no keyword.
        mark_keywords_ignore_case(&mut tokens, KEYWORDS, |t, i| {
            let adjacent = |a: usize, b: usize| match (t.get(a), t.get(b)) {
                (Some(a), Some(b)) => a.span.end == b.span.start,
                _ => false,
            };
            let before = i.checked_sub(1).is_some_and(|p| {
                adjacent(p, i) && matches!(t[p].text.as_str(), "$" | "." | "-" | ":" | "@")
            });
            let after = t.get(i + 1).is_some_and(|n| {
                n.text == "=" || (adjacent(i, i + 1) && matches!(n.text.as_str(), "-" | ":"))
            });
            before || after
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// Symbols in PowerShell tokens (as produced by [`lex::tokenize`] from
/// `src`).
pub fn symbols(src: &str, tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let b = src.as_bytes();
    // Code tokens: no comments, and no line-continuation backticks (the
    // token after one does not start a line).
    let mut toks: Vec<&TokenDecl> = Vec::with_capacity(tokens.len());
    let mut new_line: Vec<bool> = Vec::with_capacity(tokens.len());
    // Whether each is escaped by a backtick right before it (`` `{ `` is
    // a character, not a block).
    let mut escaped: Vec<bool> = Vec::with_capacity(tokens.len());
    let mut continued = false;
    let mut prev_end = 0usize;
    let mut tick_end = None;
    for t in tokens {
        if t.class == TokenClass::Comment {
            continue;
        }
        let (start, end) = (t.span.start as usize, t.span.end as usize);
        let is_escaped = tick_end == Some(start);
        tick_end = None;
        if t.text == "`" && !is_escaped {
            if matches!(b.get(end), Some(b'\n' | b'\r')) {
                continued = true;
                continue;
            }
            tick_end = Some(end);
        }
        escaped.push(is_escaped);
        let broke = b
            .get(prev_end..start)
            .is_some_and(|gap| gap.iter().any(|&c| c == b'\n' || c == b'\r'));
        new_line.push(broke && !continued);
        toks.push(t);
        continued = false;
        prev_end = end;
    }
    let plain = |t: &TokenDecl| !matches!(t.class, TokenClass::Literal | TokenClass::Identifier);
    let table = |open: &str, close: &str| {
        let mut out = vec![None; toks.len()];
        let mut stack = Vec::new();
        for (i, t) in toks.iter().enumerate() {
            if !plain(t) || escaped.get(i) == Some(&true) {
                continue;
            }
            if t.text == open {
                stack.push(i);
            } else if t.text == close {
                if let Some(o) = stack.pop() {
                    out[o] = Some(i);
                }
            }
        }
        out
    };
    // The opener of each closer.
    let openers = |closes: &[Option<usize>]| {
        let mut out = vec![None; toks.len()];
        for (open, close) in closes.iter().enumerate() {
            if let Some(slot) = close.and_then(|c| out.get_mut(c)) {
                *slot = Some(open);
            }
        }
        out
    };
    let parens = table("(", ")");
    let squares = table("[", "]");
    let mut s = Scanner {
        braces: table("{", "}"),
        paren_opens: openers(&parens),
        square_opens: openers(&squares),
        parens,
        squares,
        toks: &toks,
        new_line: &new_line,
        escaped: &escaped,
        out: Vec::new(),
        depth: 0,
    };
    s.body(0, toks.len());
    s.out
}

struct Scanner<'a> {
    toks: &'a [&'a TokenDecl],
    /// Whether each token starts a line (a line continued with a backtick
    /// does not end).
    new_line: &'a [bool],
    /// Whether each token is escaped by a backtick.
    escaped: &'a [bool],
    /// The closer of each `{`, `(` and `[`, each kind matched on its own.
    braces: Vec<Option<usize>>,
    parens: Vec<Option<usize>>,
    squares: Vec<Option<usize>>,
    /// The opener of each `)` and `]`.
    paren_opens: Vec<Option<usize>>,
    square_opens: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    depth: usize,
}

impl<'a> Scanner<'a> {
    fn text(&self, c: usize) -> &'a str {
        self.toks.get(c).map_or("", |t| t.text.as_str())
    }

    /// A word: an identifier token that is not a whole variable (`$_`,
    /// `${x}`).
    fn is_ident(&self, c: usize) -> bool {
        self.toks
            .get(c)
            .is_some_and(|t| t.class == TokenClass::Identifier && !t.text.starts_with('$'))
    }

    /// Whether `c` is the word `w` (in any case).
    fn word(&self, c: usize, w: &str) -> bool {
        self.is_ident(c) && self.text(c).eq_ignore_ascii_case(w)
    }

    /// Whether `c` is the punctuation `p` (not a literal holding it, nor
    /// escaped).
    fn punct(&self, c: usize, p: &str) -> bool {
        self.escaped.get(c) != Some(&true)
            && self.toks.get(c).is_some_and(|t| {
                t.text == p && !matches!(t.class, TokenClass::Literal | TokenClass::Identifier)
            })
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        match (self.toks.get(a), self.toks.get(b)) {
            (Some(a), Some(b)) => a.span.end == b.span.start,
            _ => false,
        }
    }

    fn starts_line(&self, c: usize) -> bool {
        self.new_line.get(c).copied().unwrap_or(false)
    }

    /// The closer of the opener at `c` (from `table`), if before `hi`.
    fn close(table: &[Option<usize>], c: usize, hi: usize) -> Option<usize> {
        table.get(c).copied().flatten().filter(|&x| x < hi)
    }

    fn brace(&self, c: usize, hi: usize) -> Option<usize> {
        if !self.punct(c, "{") {
            return None;
        }
        Self::close(&self.braces, c, hi)
    }

    fn paren(&self, c: usize, hi: usize) -> Option<usize> {
        if !self.punct(c, "(") {
            return None;
        }
        Self::close(&self.parens, c, hi)
    }

    fn square(&self, c: usize, hi: usize) -> Option<usize> {
        if !self.punct(c, "[") {
            return None;
        }
        Self::close(&self.squares, c, hi)
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        let (Some(a), Some(b)) = (self.toks.get(first), self.toks.get(last)) else {
            return;
        };
        self.out.push(SymbolDecl::new(
            name,
            kind,
            Some(lang.to_string()),
            span_between(&a.span, &b.span),
        ));
    }

    /// Whether a statement can start at `c`: at the start of the range or
    /// of a line, after `;`, `{` or `}`, or after a `param(...)` block.
    fn stmt_start(&self, c: usize, lo: usize) -> bool {
        c == lo
            || self.starts_line(c)
            || c.checked_sub(1).is_some_and(|p| {
                self.punct(p, ";")
                    || self.punct(p, "{")
                    || self.punct(p, "}")
                    || self.closes_param(p, lo)
            })
    }

    /// Whether `p` is the `)` of a `param(...)` block in `[lo, ..)`: the
    /// keyword right before its `(`, not a member, variable or parameter
    /// of that name (`.param(`, `$param(`, `-param(`).
    fn closes_param(&self, p: usize, lo: usize) -> bool {
        if !self.punct(p, ")") {
            return false;
        }
        let Some(open) = self.paren_opens.get(p).copied().flatten() else {
            return false;
        };
        let Some(kw) = open.checked_sub(1).filter(|&k| k >= lo) else {
            return false;
        };
        if !self.word(kw, "param") {
            return false;
        }
        !kw.checked_sub(1).is_some_and(|q| {
            self.adjacent(q, kw) && matches!(self.text(q), "." | "$" | "-" | ":" | "@")
        })
    }

    /// The first token of the attributes (`[Flags()]`, `[DscResource()]`)
    /// before the type keyword at `c`: bracket groups ending in `)]`, back
    /// to the earliest one that starts a statement. `c` itself when there
    /// is none, or when a symbol was already found among them.
    fn attributes_start(&self, c: usize, lo: usize) -> usize {
        let mut first = c;
        let mut best = c;
        while first >= lo + 2 && self.punct(first - 1, "]") && self.punct(first - 2, ")") {
            let open = self.square_opens.get(first - 1).copied().flatten();
            let Some(open) = open.filter(|&o| o >= lo) else {
                break;
            };
            first = open;
            if self.stmt_start(first, lo) {
                best = first;
            }
        }
        let start = self.toks.get(best).map_or(0, |t| t.span.start);
        if self.out.last().is_some_and(|s| s.span.start > start) {
            return c;
        }
        best
    }

    fn body(&mut self, lo: usize, hi: usize) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi);
        self.depth -= 1;
    }

    /// Declarations in code positions `[lo, hi)`.
    fn body_inner(&mut self, lo: usize, hi: usize) {
        let mut c = lo;
        while c < hi {
            if self.is_ident(c) {
                let t = self.text(c);
                let lang = ["function", "filter", "workflow", "configuration"]
                    .into_iter()
                    .find(|k| t.eq_ignore_ascii_case(k));
                let next = if let Some(lang) = lang {
                    self.function(c, lo, hi, lang)
                } else if t.eq_ignore_ascii_case("class") {
                    self.class(c, lo, hi)
                } else if t.eq_ignore_ascii_case("enum") {
                    self.enumeration(c, lo, hi)
                } else {
                    None
                };
                if let Some(next) = next {
                    c = next;
                    continue;
                }
            }
            if let Some(close) = self.brace(c, hi) {
                self.body(c + 1, close);
                c = close + 1;
                continue;
            }
            c += 1;
        }
    }

    /// `function NAME [(...)] { ... }` at `c` (also `filter`, `workflow`,
    /// `configuration`); returns where to go on.
    fn function(&mut self, c: usize, lo: usize, hi: usize, lang: &str) -> Option<usize> {
        if !self.stmt_start(c, lo) {
            return None;
        }
        let n = c + 1;
        // The name: adjacent tokens (`Get-Item`, `script:Do.It`), after a
        // space on the keyword's line.
        if n >= hi || !self.name_start(n) || self.adjacent(c, n) || self.starts_line(n) {
            return None;
        }
        let mut last = n;
        let mut name = self.text(n).to_string();
        while last + 1 < hi && self.adjacent(last, last + 1) && self.name_part(last + 1) {
            if last - n >= HEADER {
                return None;
            }
            last += 1;
            name.push_str(self.text(last));
        }
        for scope in SCOPES {
            let cut = name
                .get(..scope.len())
                .filter(|p| p.eq_ignore_ascii_case(scope))
                .and_then(|_| name.get(scope.len()..))
                .filter(|rest| !rest.is_empty());
            if let Some(rest) = cut {
                name = rest.to_string();
                break;
            }
        }
        let mut k = last + 1;
        if let Some(close) = self.paren(k, hi) {
            k = close + 1;
        }
        let close = self.brace(k, hi)?;
        self.push(name, SymbolKind::Function, lang, c, close);
        self.body(k + 1, close);
        Some(close + 1)
    }

    /// A word or a number (`7z`): what a function name starts with.
    fn name_start(&self, c: usize) -> bool {
        self.is_ident(c)
            || self.toks.get(c).is_some_and(|t| {
                t.class == TokenClass::Literal && t.text.starts_with(|ch: char| ch.is_ascii_digit())
            })
    }

    /// Whether the token at `c` can continue a function name.
    fn name_part(&self, c: usize) -> bool {
        let Some(t) = self.toks.get(c) else {
            return false;
        };
        match t.class {
            TokenClass::Identifier | TokenClass::Literal => self.name_start(c),
            _ => matches!(
                t.text.as_str(),
                "-" | "." | ":" | "?" | "!" | "*" | "+" | "~" | "^" | "%" | "\\" | "/" | "[" | "]"
                    // Inside a name a `#` starts no comment, and PowerShell
                    // reads the en dash, em dash and horizontal bar as `-`.
                    // The hyphens U+2010 and U+2011 and the minus sign
                    // U+2212 are plain name characters.
                    | "#" | "\u{2013}" | "\u{2014}" | "\u{2015}"
                    | "\u{2010}" | "\u{2011}" | "\u{2212}"
            ),
        }
    }

    /// The `{` of a class or enum body after its name at `n`: within
    /// [`HEADER`] tokens of a base list (`: Base, IFace[T]`).
    fn type_body(&self, n: usize, hi: usize) -> Option<(usize, usize)> {
        let mut k = n + 1;
        while k < hi && k <= n + HEADER {
            if let Some(close) = self.brace(k, hi) {
                return Some((k, close));
            }
            let base = self.is_ident(k)
                || self.punct(k, ":")
                || self.punct(k, ",")
                || self.punct(k, ".")
                || self.punct(k, "[")
                || self.punct(k, "]");
            if !base {
                return None;
            }
            k += 1;
        }
        None
    }

    /// The name position of a `class` or `enum` at `c`: a statement start
    /// (or after an attribute's `]`), the name on the keyword's line.
    fn type_name(&self, c: usize, lo: usize, hi: usize) -> Option<usize> {
        let after_attribute = c.checked_sub(1).is_some_and(|p| self.punct(p, "]"));
        if !(self.stmt_start(c, lo) || (c > lo && after_attribute)) {
            return None;
        }
        let n = c + 1;
        let ok = n < hi && self.is_ident(n) && !self.adjacent(c, n) && !self.starts_line(n);
        ok.then_some(n)
    }

    /// `class NAME [: BASE, ...] { members }` at `c`.
    fn class(&mut self, c: usize, lo: usize, hi: usize) -> Option<usize> {
        let n = self.type_name(c, lo, hi)?;
        let (open, close) = self.type_body(n, hi)?;
        let name = self.text(n).to_string();
        let first = self.attributes_start(c, lo);
        self.push(name.clone(), SymbolKind::Type, "class", first, close);
        self.members(open + 1, close, &name);
        Some(close + 1)
    }

    /// `enum NAME [: TYPE] { labels }` at `c`.
    fn enumeration(&mut self, c: usize, lo: usize, hi: usize) -> Option<usize> {
        let n = self.type_name(c, lo, hi)?;
        let (open, close) = self.type_body(n, hi)?;
        let first = self.attributes_start(c, lo);
        self.push(
            self.text(n).to_string(),
            SymbolKind::Type,
            "enum",
            first,
            close,
        );
        let mut k = open + 1;
        while k < close {
            let first = k == open + 1 || self.starts_line(k) || self.punct(k - 1, ";");
            if !(first && self.is_ident(k)) {
                k += 1;
                continue;
            }
            // A label, through its value: to the end of its line or `;`.
            let mut j = k + 1;
            while j < close && !self.starts_line(j) && !self.punct(j, ";") {
                j += 1;
            }
            let name = self.text(k).to_string();
            self.push(name, SymbolKind::Constant, "enum_member", k, j - 1);
            k = j;
        }
        Some(close + 1)
    }

    /// The members of the class `class` in `[lo, hi)`.
    fn members(&mut self, lo: usize, hi: usize, class: &str) {
        let mut k = lo;
        while k < hi {
            // Attributes, a type and modifiers before the member.
            let first = k;
            loop {
                if self.word(k, "hidden") || self.word(k, "static") {
                    k += 1;
                } else if let Some(close) = self.square(k, hi) {
                    k = close + 1;
                } else {
                    break;
                }
            }
            if k >= hi {
                break;
            }
            if self.punct(k, "$") && k + 1 < hi && self.is_ident(k + 1) && self.adjacent(k, k + 1) {
                k = self.property(first, k + 1, hi);
            } else if let Some(next) = self.method(first, k, hi, class) {
                k = next;
            } else if let Some(close) = self.brace(k, hi) {
                k = close + 1;
            } else {
                k += 1;
            }
        }
    }

    /// A property whose first token is `first` and name `n`: through the
    /// end of its statement (a `;`, or the end of a line that does not end
    /// in `=` or `,`). Returns where to go on.
    fn property(&mut self, first: usize, n: usize, hi: usize) -> usize {
        let mut j = n + 1;
        while j < hi {
            if self.punct(j, ";") {
                break;
            }
            if self.starts_line(j) && !(self.punct(j - 1, "=") || self.punct(j - 1, ",")) {
                break;
            }
            let group = self
                .brace(j, hi)
                .or_else(|| self.paren(j, hi))
                .or_else(|| self.square(j, hi));
            j = group.map_or(j + 1, |close| close + 1);
        }
        let name = self.text(n).to_string();
        self.push(name, SymbolKind::Variable, "property", first, j - 1);
        if j < hi && self.punct(j, ";") {
            j + 1
        } else {
            j
        }
    }

    /// A method `NAME(...) [: base(...)] { ... }` whose first token is
    /// `first` and name `k`; returns where to go on.
    fn method(&mut self, first: usize, k: usize, hi: usize, class: &str) -> Option<usize> {
        if !self.is_ident(k) {
            return None;
        }
        let mut q = self.paren(k + 1, hi)? + 1;
        if self.punct(q, ":") && self.word(q + 1, "base") {
            q = self.paren(q + 2, hi)? + 1;
        }
        let close = self.brace(q, hi)?;
        let name = self.text(k);
        let lang = if name.eq_ignore_ascii_case(class) {
            "constructor"
        } else {
            "method"
        };
        self.push(name.to_string(), SymbolKind::Method, lang, first, close);
        self.body(q + 1, close);
        Some(close + 1)
    }
}

#[cfg(test)]
mod tests;
