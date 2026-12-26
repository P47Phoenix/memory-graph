//! Shell extractor (sh, bash, zsh, ksh): a token-stream scanner, not a
//! parser.
//!
//! | Shell | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `name() { ... }`, `function name { ... }`, `function name() ( ... )` | Function | `function` |
//! | `export NAME[=value]`, `declare -x NAME` / `typeset -x` | Variable | `export` / `declare` |
//! | `readonly NAME[=value]`, `declare -r NAME` / `typeset -r` | Constant | `readonly` / `declare` |
//!
//! A function's span runs from its first token (`function` or the name)
//! through the end of its `{ ... }` or `( ... )` body; functions defined
//! inside functions nest. Names may contain `-`, `:`, `.` and `@`
//! (`foo-bar::baz()`). A variable's span runs from the keyword (the name
//! for the second and later names of one command) through its value.
//! Declarations are recognized in command position only (line start or
//! after `;` `&` `|` `{` `(` `then` `do` `else`).
//! A declaration nested in [`MAX_DEPTH`] (64) or more others is not a
//! symbol; what follows the nest is found as usual.
//!
//! A backslash outside quotes escapes the next character: `\"` opens no
//! string, `\{`, `\(`, `\;` and `\#` are plain text, and one before a line
//! break joins the two lines (see `escape.rs`).
//!
//! Known limits: a function whose body is a bare compound command
//! (`f() if ...; fi`) is not a symbol; `export -f` / `declare -f` and
//! `declare` without `-r`/`-x` are ignored; a `case` word used as a plain
//! argument (`echo case`) confuses the matching of `)` inside a `(...)`
//! body; plain `NAME=value` assignments and `local` are not symbols; zsh's
//! multi-name `function a b c { ... }` is not a symbol (only one name per
//! definition is recognized).
use graph_core::scan::{mark_keywords, span_between, NestedEnds, Step};
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

mod escape;

pub struct ShellExtractor;

/// POSIX/bash reserved words. They are only reserved in command position
/// (`in` only as the third word of `for`/`case`/`select`), so
/// `is_plain_word` keeps `echo done`, `$if` and `fi.txt` identifiers.
const KEYWORDS: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in", "select",
    "then", "time", "until", "while",
];

/// Tokenizer dialect used for shell scripts.
pub const SHELL_TOKENIZER: TokenizerOptions = TokenizerOptions::SHELL;

impl Extractor for ShellExtractor {
    fn language(&self) -> &str {
        "shell"
    }

    fn extensions(&self) -> &[&str] {
        &["sh", "bash", "zsh", "ksh"]
    }

    fn version(&self) -> String {
        // `kw1`: reserved words are classed `keyword` (#143).
        // `deep1`: symbols nest to `MAX_DEPTH` at most (#463).
        // `scan-3`: a backslash outside quotes escapes the next character and
        // joins lines (#471).
        format!("shell-scan-3+kw1+deep1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let masked = escape::mask(source);
        let mut tokens = tokenize_with(masked.as_deref().unwrap_or(source), SHELL_TOKENIZER);
        let symbols = symbols(&tokens);
        // After the symbol scan, which reads identifiers as it always has.
        mark_keywords(&mut tokens, KEYWORDS, is_plain_word);
        if masked.is_some() {
            escape::unmask(&mut tokens, source);
        }
        Extraction {
            symbols,
            tokens,
            has_errors: false,
        }
    }
}

/// Symbols in shell tokens (as produced with [`SHELL_TOKENIZER`]; the
/// extractor hides escaped characters first). A `\` token at the end of a
/// line is a line continuation.
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let (code, joined) = code_index(tokens);
    let mut s = Scanner {
        tokens,
        code: &code,
        joined: &joined,
        out: Vec::new(),
        braces: NestedEnds::new(),
        parens: paren_table(tokens, &code),
    };
    for c in 0..code.len() {
        if s.command_position(c) {
            s.function(c);
            s.variables(c);
        }
    }
    drop_overlaps(s.out)
}

/// How line continuations join a token to the one before it.
#[derive(Clone, Copy, PartialEq)]
enum Join {
    No,
    /// They are on one line.
    Line,
    /// They are one word: `a\` and, at the start of the next line, `b`.
    Word,
}

/// The tokens that are neither comments nor line continuations, and how a
/// continuation joins each to the token before it.
fn code_index(tokens: &[TokenDecl]) -> (Vec<usize>, Vec<Join>) {
    let (mut code, mut joined) = (Vec::new(), Vec::new());
    // Last line of the last code token, and the line a continuation joins to it.
    let (mut last, mut next) = (None, None);
    // Where the word of that token goes on: at its end, or after a `\` there
    // at the start of the next line.
    let mut word_end = None;
    for (i, t) in tokens.iter().enumerate() {
        let line = t.span.start_line;
        if t.class == TokenClass::Comment {
            continue;
        }
        let touches = |end| end == Some((line, t.span.start_col));
        let ends_line = tokens.get(i + 1).is_none_or(|n| n.span.start_line > line);
        if t.text == "\\" && ends_line {
            word_end = touches(word_end).then_some((line + 1, 1));
            next = (last == Some(line) || next == Some(line)).then_some(line + 1);
            continue;
        }
        code.push(i);
        joined.push(if next != Some(line) {
            Join::No
        } else if touches(word_end) {
            Join::Word
        } else {
            Join::Line
        });
        (last, next) = (Some(t.span.end_line), None);
        word_end = Some((t.span.end_line, t.span.end_col));
    }
    (code, joined)
}

/// Declarations nested in this many others or more are not reported (#463):
/// the store's work for a symbol grows with its depth. What follows the nest
/// is.
pub const MAX_DEPTH: usize = 64;

/// Keeps symbols whose spans nest or are disjoint: on odd input (an
/// `export` value group running into a function body) a symbol that would
/// partially overlap an earlier-starting one is dropped. So is one nested in
/// [`MAX_DEPTH`] others.
fn drop_overlaps(mut syms: Vec<SymbolDecl>) -> Vec<SymbolDecl> {
    syms.sort_by_key(|s| (s.span.start, std::cmp::Reverse(s.span.end)));
    let mut open: Vec<u64> = Vec::new();
    let mut out = Vec::with_capacity(syms.len());
    for s in syms {
        let (start, end) = (u64::from(s.span.start), u64::from(s.span.end));
        while open.last().is_some_and(|&e| e <= start) {
            open.pop();
        }
        if open.len() >= MAX_DEPTH || open.last().is_some_and(|&e| end > e) {
            continue;
        }
        open.push(end);
        out.push(s);
    }
    out
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    /// Whether a line continuation joins each code token to the one before.
    joined: &'a [Join],
    out: Vec<SymbolDecl>,
    /// `{` closers, remembered between lookups.
    braces: NestedEnds,
    /// `(` closers.
    parens: Vec<Option<usize>>,
}

/// The code position of the `)` closing each `(`. Only parentheses count; a
/// `)` directly inside `case ... esac` ends a pattern, it closes nothing.
fn paren_table(tokens: &[TokenDecl], code: &[usize]) -> Vec<Option<usize>> {
    let mut out = vec![None; code.len()];
    let mut open: Vec<usize> = Vec::new();
    // How many parentheses were open at each `case`.
    let mut cases: Vec<usize> = Vec::new();
    for (k, &i) in code.iter().enumerate() {
        match (tokens[i].class, tokens[i].text.as_str()) {
            (TokenClass::Identifier, "case") => cases.push(open.len()),
            (TokenClass::Identifier, "esac") => {
                cases.pop();
            }
            (TokenClass::Identifier | TokenClass::Literal, _) => {}
            (_, "(") => open.push(k),
            (_, ")") if cases.last() != Some(&open.len()) => {
                if let Some(o) = open.pop() {
                    out[o] = Some(k);
                }
            }
            _ => {}
        }
    }
    out
}

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    fn is_punct(&self, c: usize, p: &str) -> bool {
        c < self.code.len() && self.tok(c).class != TokenClass::Literal && self.text(c) == p
    }

    fn is_word(&self, c: usize, w: &str) -> bool {
        c < self.code.len() && self.tok(c).class == TokenClass::Identifier && self.text(c) == w
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        b < self.code.len()
            && (self.tok(a).span.end == self.tok(b).span.start || self.joined[b] == Join::Word)
    }

    /// Whether code token `b` is on the line of the one before it, `b - 1`.
    fn same_line(&self, b: usize) -> bool {
        b < self.code.len()
            && (self.joined[b] != Join::No
                || self.tok(b - 1).span.end_line == self.tok(b).span.start_line)
    }

    /// A command separator or closer that ends an `export` word list.
    fn is_separator(&self, c: usize) -> bool {
        c < self.code.len()
            && self.tok(c).class != TokenClass::Literal
            && matches!(self.text(c), ";" | "&" | "|" | ")" | "}")
    }

    fn command_position(&self, c: usize) -> bool {
        if c == 0 || !self.same_line(c) {
            return true;
        }
        let p = c - 1;
        matches!(self.text(p), ";" | "&" | "|" | "{" | "(")
            && self.tok(p).class != TokenClass::Literal
            || ["then", "do", "else"].iter().any(|w| self.is_word(p, w))
    }

    /// A function name starting at `c`: adjacent identifier pieces joined by
    /// `-` `:` `.` `@`. Returns (name, last code position of the name).
    fn name(&self, c: usize) -> Option<(String, usize)> {
        let ok_start = |k: usize| {
            let t = self.tok(k);
            t.class == TokenClass::Identifier && !t.text.starts_with('$')
        };
        if c >= self.code.len() || !ok_start(c) {
            return None;
        }
        let mut name = self.text(c).to_string();
        let mut last = c;
        while self.adjacent(last, last + 1) {
            let k = last + 1;
            let t = self.tok(k);
            let piece = matches!(t.text.as_str(), "-" | ":" | "." | "@" | "+")
                || (t.class == TokenClass::Identifier && !t.text.starts_with('$'))
                || (t.class == TokenClass::Literal && t.text.bytes().all(|b| b.is_ascii_digit()));
            if !piece {
                break;
            }
            name.push_str(&t.text);
            last = k;
        }
        Some((name, last))
    }

    /// `name() body` or `function name [()] body` at `c`.
    fn function(&mut self, c: usize) {
        let keyword = self.is_word(c, "function");
        let (name, mut k) = if keyword {
            if !self.same_line(c + 1) {
                return;
            }
            match self.name(c + 1) {
                Some((n, last)) => (n, last + 1),
                None => return,
            }
        } else {
            match self.name(c) {
                Some((n, last)) => (n, last + 1),
                None => return,
            }
        };
        let parens = self.is_punct(k, "(") && self.is_punct(k + 1, ")");
        if parens {
            k += 2;
        } else if !keyword {
            return;
        }
        if name == "function" && !keyword {
            return;
        }
        // `{)` opens nothing (see `close_of`).
        let group = self.is_punct(k, "{") && !self.is_punct(k + 1, ")");
        if !(group || self.is_punct(k, "(")) {
            return;
        }
        let Some(close) = self.close_of(k) else {
            return;
        };
        let span = span_between(&self.tok(c).span, &self.tok(close).span);
        self.out.push(SymbolDecl {
            owner: None,
            name,
            kind: SymbolKind::Function,
            lang_kind: Some("function".into()),
            span,
        });
    }

    /// The code position closing the `{` or `(` at `open`. Only the same
    /// kind of delimiter counts; inside `case ... esac` a `)` that would close
    /// below the `case`'s own depth is a pattern terminator.
    fn close_of(&self, open: usize) -> Option<usize> {
        if self.text(open) == "{" {
            // Memoized: one `{` scan per `function f() {` over a long
            // unclosed run would be quadratic.
            return self.braces.find(open, self.code.len(), |k| {
                let t = self.tok(k);
                match t.text.as_str() {
                    _ if matches!(t.class, TokenClass::Identifier | TokenClass::Literal) => {
                        Step::Other
                    }
                    // `{)` is a `case` pattern: no group starts with `)`.
                    "{" if self.is_punct(k + 1, ")") => Step::Other,
                    "{" => Step::Open,
                    "}" => Step::Close,
                    _ => Step::Other,
                }
            });
        }
        self.parens[open]
    }

    /// Whether the word at `c` starts a declaration read by `variables`.
    fn declares(&self, c: usize) -> bool {
        ["export", "readonly", "declare", "typeset"]
            .iter()
            .any(|w| self.is_word(c, w))
    }

    /// `export` / `readonly` / `declare -r|-x` / `typeset -r|-x` at `c`.
    fn variables(&mut self, c: usize) {
        if !self.declares(c) {
            return;
        }
        let kw = self.text(c).to_string();
        let n = self.code.len();
        let mut k = c + 1;
        let mut flags = String::new();
        // Options: `-rx`, `+x`, `--`.
        while self.same_line(k) && matches!(self.text(k), "-" | "+") {
            let mut e = k;
            while self.adjacent(e, e + 1) && self.tok(e + 1).class != TokenClass::Literal {
                e += 1;
                flags.push_str(self.text(e));
            }
            k = e + 1;
        }
        if flags.contains(['f', 'F', 'n', 'p']) {
            return;
        }
        let (kind, lang) = match kw.as_str() {
            "export" => (SymbolKind::Variable, "export"),
            "readonly" => (SymbolKind::Constant, "readonly"),
            _ if flags.contains('r') => (SymbolKind::Constant, "declare"),
            _ if flags.contains('x') => (SymbolKind::Variable, "declare"),
            _ => return,
        };
        let mut first = true;
        while k < n && self.same_line(k) {
            // The next declaration reads the rest (`export A={export B=...`
            // on one long line would be read once per `export`).
            if self.is_separator(k) || self.declares(k) && self.command_position(k) {
                break;
            }
            let start = k;
            // The word runs through adjacent tokens (and groups after `$`/`=`).
            let mut last = k;
            let mut e = k;
            loop {
                if self.is_punct(e, "(") && e > start {
                    match self.close_of(e) {
                        Some(close) => e = close,
                        None => break,
                    }
                }
                last = e;
                if !self.adjacent(e, e + 1)
                    || self.is_separator(e + 1)
                    || self.declares(e + 1) && self.command_position(e + 1)
                {
                    break;
                }
                e += 1;
            }
            let t = self.tok(start);
            let is_name = t.class == TokenClass::Identifier
                && !t.text.starts_with('$')
                && (start == last
                    || self.is_punct(start + 1, "=")
                    || self.is_punct(start + 1, "+"));
            if is_name {
                let from = if first { c } else { start };
                let span = span_between(&self.tok(from).span, &self.tok(last).span);
                self.out.push(SymbolDecl {
                    owner: None,
                    name: t.text.clone(),
                    kind,
                    lang_kind: Some(lang.into()),
                    span,
                });
                first = false;
            }
            k = last + 1;
        }
    }
}

/// Whether the reserved word at `i` is used as a plain word: glued to a
/// neighbour (`$if`, `-do`, `fi.txt`, `done=1`) or not in command position
/// (an argument, as in `echo done`). `in` is reserved only as the third word
/// of `for`/`case`/`select`.
fn is_plain_word(t: &[TokenDecl], i: usize) -> bool {
    let code = |j: &usize| t[*j].class != TokenClass::Comment;
    if let Some(n) = t.get(i + 1) {
        if t[i].span.end == n.span.start && !n.text.starts_with([';', '&', '|', ')', '(']) {
            return true;
        }
    }
    let Some(p) = (0..i).rev().find(code) else {
        return false;
    };
    if in_array_literal(t, i) {
        return true;
    }
    if t[i].text == "in" {
        let pp = (0..p).rev().find(code);
        return !pp.is_some_and(|q| matches!(t[q].text.as_str(), "for" | "case" | "select"));
    }
    let op = t[p].text.ends_with([';', '&', '|', '(', '{', '!', '`']);
    if t[p].span.end == t[i].span.start && !op {
        return true;
    }
    let new_line = t[p].span.end_line < t[i].span.start_line && t[p].text != "\\";
    let after_kw = matches!(
        t[p].text.as_str(),
        "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "time"
    );
    !(new_line || op || after_kw)
}

/// Whether `i` sits inside an array literal `name=( ... )` (or `+=(`): the
/// nearest unclosed `(` before it directly follows a glued `=`. The walk back
/// is bounded, so a huge file stays linear.
fn in_array_literal(t: &[TokenDecl], i: usize) -> bool {
    let mut depth = 0usize;
    for j in (i.saturating_sub(512)..i).rev() {
        match t[j].text.as_str() {
            ")" => depth += 1,
            "(" if depth > 0 => depth -= 1,
            "(" => {
                return j > 0
                    && t[j - 1].text.ends_with('=')
                    && t[j - 1].span.end == t[j].span.start;
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests;
