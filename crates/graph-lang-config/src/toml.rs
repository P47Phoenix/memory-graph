//! TOML: strings (`"..."`, `'...'`, `"""..."""`, `'''...'''`) and `#`
//! comments are lexed here, one token each; the text between them goes
//! through the shared tokenizer a line at a time. Statements are found over
//! the tokens: a line whose first token is `[` is a table header (`[[` an
//! array-of-tables header), one with an `=` a key/value pair whose value
//! runs through its brackets (a multi-line array) to the end of its line.
use crate::{line_end, trim_cr, unquote, Out, TOML_TOKENIZER};
use graph_core::scan::{code_close_table, code_index};
use graph_core::{Extraction, SymbolKind, TokenClass, TokenDecl};

pub(crate) fn extract(src: &str) -> Extraction {
    let mut out = Out::new(src);
    let lex_error = lex(src, &mut out);
    let code = code_index(&out.tokens, &[TokenClass::Comment]);
    let has_errors = lex_error || !balanced(&out.tokens, &code);
    if !has_errors {
        statements(src, &mut out, &code);
    }
    out.finish(has_errors)
}

/// Tokens for the whole source; returns whether a string was unterminated.
fn lex(src: &str, out: &mut Out) -> bool {
    let b = src.as_bytes();
    let mut error = false;
    // After one multi-line string never closes, later ones end at their
    // line end instead of scanning the rest of the file again.
    let (mut off_basic, mut off_literal) = (false, false);
    let mut gap = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c != b'#' && c != b'"' && c != b'\'' {
            i += 1;
            continue;
        }
        out.chunk(gap, i, TOML_TOKENIZER);
        // Computed only when used: a string that closes never scans to its
        // line end, so a long line of strings stays linear.
        let le = || trim_cr(b, i, line_end(b, i));
        let (end, class) = if c == b'#' {
            (le(), TokenClass::Comment)
        } else if b[i..].starts_with(if c == b'"' { b"\"\"\"" } else { b"'''" }) {
            let off = if c == b'"' {
                &mut off_basic
            } else {
                &mut off_literal
            };
            match (!*off).then(|| multi_line_end(b, i, c)).flatten() {
                Some(e) => (e, TokenClass::Literal),
                None => {
                    *off = true;
                    error = true;
                    (le(), TokenClass::Literal)
                }
            }
        } else {
            match single_line_end(b, i, c) {
                Some(e) => (e, TokenClass::Literal),
                None => {
                    error = true;
                    (le(), TokenClass::Literal)
                }
            }
        };
        out.lit(i, end, class);
        i = end;
        gap = end;
    }
    out.chunk(gap, b.len(), TOML_TOKENIZER);
    error
}

/// End of a `"..."` (escapes) or `'...'` string at `i` closing on its line.
fn single_line_end(b: &[u8], i: usize, q: u8) -> Option<usize> {
    let mut k = i + 1;
    while k < b.len() {
        match b[k] {
            b'\n' => return None,
            b'\\' if q == b'"' && b.get(k + 1) == Some(&b'\n') => return None,
            b'\\' if q == b'"' => k += 2,
            c if c == q => return Some(k + 1),
            _ => k += 1,
        }
    }
    None
}

/// End of a `"""` (escapes) or `'''` string at `i`, after up to two more
/// quotes that belong to its content (`"""a""""`).
fn multi_line_end(b: &[u8], i: usize, q: u8) -> Option<usize> {
    let mut k = i + 3;
    while k < b.len() {
        if q == b'"' && b[k] == b'\\' {
            k += 2;
            continue;
        }
        if b[k] == q && b.get(k + 1) == Some(&q) && b.get(k + 2) == Some(&q) {
            let mut e = k + 3;
            let mut extra = 0;
            while extra < 2 && b.get(e) == Some(&q) {
                e += 1;
                extra += 1;
            }
            return Some(e);
        }
        k += 1;
    }
    None
}

fn balanced(tokens: &[TokenDecl], code: &[usize]) -> bool {
    let mut stack = Vec::new();
    for &i in code {
        match tokens[i].text.as_str() {
            "[" => stack.push("]"),
            "{" => stack.push("}"),
            t @ ("]" | "}") if stack.pop() != Some(t) => return false,
            _ => {}
        }
    }
    stack.is_empty()
}

/// Tables and keys over the code tokens.
fn statements(src: &str, out: &mut Out, code: &[usize]) {
    let closes = code_close_table(&out.tokens, code);
    let n = code.len();
    let mut table: Option<usize> = None;
    let mut c = 0;
    while c < n {
        let s = Stmt {
            tokens: &out.tokens,
            code,
            end: stmt_end(&out.tokens, code, &closes, c),
            line: out.tokens[code[c]].span.start_line,
        };
        let end = s.end;
        if s.text(c) == "[" {
            let array = c < end && s.text(c + 1) == "[" && s.adjacent(c);
            let inner = if array { c + 2 } else { c + 1 };
            let mut k = inner;
            while s.on_line(k) && s.text(k) != "]" {
                k += 1;
            }
            let closed = s.on_line(k)
                && (!array || (s.on_line(k + 1) && s.text(k + 1) == "]" && s.adjacent(k)));
            let header = (closed && k > inner).then(|| s.slice(src, inner, k - 1));
            let lk = if array { "array_table" } else { "table" };
            out.close_at(table, (c > 0).then(|| code[c - 1]));
            table = header.and_then(|h| out.open(unquote(h), SymbolKind::Module, lk, code[c], 1));
        } else {
            let mut k = c;
            while s.on_line(k) && s.text(k) != "=" {
                k += 1;
            }
            if s.on_line(k) && k > c {
                let name = s.slice(src, c, k - 1);
                let level = if table.is_some() { 2 } else { 1 };
                let slot = out.open(unquote(name), SymbolKind::Variable, "key", code[c], level);
                out.close_at(slot, Some(code[end]));
            }
        }
        c = end + 1;
    }
    let last = out.last_val;
    out.close_at(table, last);
}

/// The last code position of a statement starting at `c`: through any
/// bracket groups, to the last token on the line it ends on.
fn stmt_end(tokens: &[TokenDecl], code: &[usize], closes: &[Option<usize>], c: usize) -> usize {
    let mut p = c;
    loop {
        if let Some(cl) = closes[p] {
            p = cl;
        }
        let here = &tokens[code[p]].span;
        if p + 1 >= code.len() || tokens[code[p + 1]].span.start_line > here.end_line {
            return p;
        }
        p += 1;
    }
}

/// One statement's code tokens.
struct Stmt<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    end: usize,
    line: u32,
}

impl<'a> Stmt<'a> {
    fn text(&self, c: usize) -> &'a str {
        &self.tokens[self.code[c]].text
    }

    /// Whether code position `k` is in the statement, on its first line.
    fn on_line(&self, k: usize) -> bool {
        k <= self.end && self.tokens[self.code[k]].span.start_line == self.line
    }

    /// Whether tokens `c` and `c + 1` touch (`[[`, `]]`).
    fn adjacent(&self, c: usize) -> bool {
        self.tokens[self.code[c]].span.end == self.tokens[self.code[c + 1]].span.start
    }

    /// Source text from code position `a` through `b`.
    fn slice<'s>(&self, src: &'s str, a: usize, b: usize) -> &'s str {
        let (s, e) = (
            self.tokens[self.code[a]].span.start as usize,
            self.tokens[self.code[b]].span.end as usize,
        );
        &src[s..e]
    }
}
