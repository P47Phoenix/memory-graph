//! PHP lexing: the shared tokenizer between the forms it cannot lex, which
//! are found here first and emitted as one token each.
//!
//! A PHP file is text with PHP code inside tags. Outside the tags every run
//! of text is tokenized on its own with the shared tokenizer's `markup`
//! dialect (as HTML files are), so no token crosses a tag. The tags
//! themselves are one Punctuation token each: `<?php` (any case, followed
//! by whitespace or the end), `<?=`, the short tag `<?` when whitespace
//! follows it (`<?xml` and Hack's `<?hh` are text), and `?>`.
//!
//! Inside the tags:
//!
//! - strings `'...'` (escapes `\\` and `\'`), `"..."` and `` `...` ``
//!   (backslash escapes; an interpolation `{$...}` or `${...}` is lexed as
//!   code is, so it may hold quotes, braces, other strings and comments,
//!   and then dropped): one Literal, over as many lines as it takes;
//! - heredocs `<<<ID`, `<<<"ID"` and nowdocs `<<<'ID'`, from `<<<` through
//!   the closing `ID`: the first later line whose first word is `ID`
//!   (indented or not, as PHP 7.3 reads them): one Literal;
//! - comments `// ...` and `# ...` (to the end of the line or the `?>`
//!   before it; `#[` opens an attribute and is code) and `/* ... */`: one
//!   Comment each;
//! - everything after `__halt_compiler();`: one Comment;
//! - a named variable `$name`: the `$` one Punctuation token and the name
//!   left to the shared tokenizer (an Identifier, so a search for `name`
//!   finds `$name`), as the fallback tokenizer has them; the scanner is
//!   told where they are ([`Lexed::vars`]) so that `$class` is no keyword.
//!
//! PHP has no regex literals and no ambiguous quote, so nothing here is a
//! guess, and an unterminated string, heredoc or block comment inside the
//! tags is an error (`has_errors`, tokens only). The one back-off: an
//! interpolation that does not close (or nests more than
//! [`MAX_TEMPLATE_DEPTH`] strings deep) is text, and so is every
//! interpolation after it, so the bytes it scanned are read once more and
//! never again. Lexing is linear.
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Span, TokenClass, TokenDecl};

use crate::PHP_TOKENIZER;

/// Deepest string-in-interpolation nesting lexed as one literal.
pub const MAX_TEMPLATE_DEPTH: usize = 32;

/// What [`tokenize`] found.
pub struct Lexed {
    pub tokens: Vec<TokenDecl>,
    /// A string, heredoc or block comment was left unterminated.
    pub error: bool,
    /// Byte ranges of the named variables (`$name`), in order.
    pub vars: Vec<(usize, usize)>,
    /// Byte ranges that are not PHP code (text outside the tags, and the
    /// opening tags), in order.
    pub outside: Vec<(usize, usize)>,
}

#[derive(Clone, Copy)]
enum Kind {
    /// One token of this class.
    Token(TokenClass),
    /// Text outside the tags: tokenized with the markup dialect.
    Text,
}

/// PHP tokens of `src`.
pub fn tokenize(src: &str) -> Lexed {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        regions: Vec::new(),
        error: false,
        vars: Vec::new(),
        outside: Vec::new(),
        depth: 0,
        templates_off: false,
    };
    lx.run();
    Lexed {
        tokens: assemble(src, &lx.regions),
        error: lx.error,
        vars: lx.vars,
        outside: lx.outside,
    }
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    regions: Vec<(usize, usize, Kind)>,
    error: bool,
    vars: Vec<(usize, usize)>,
    outside: Vec<(usize, usize)>,
    /// Interpolation nesting of the code being lexed (0 outside strings).
    depth: usize,
    /// An interpolation failed to close: every later `{$` and `${` is text.
    templates_off: bool,
}

fn trim_end(b: &[u8], start: usize, mut end: usize) -> usize {
    while end > start && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

impl Lexer<'_> {
    /// The byte length of the character at `i` (1 at the end of the input,
    /// so that callers always advance).
    fn char_len(&self, i: usize) -> usize {
        self.src
            .get(i..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8)
    }

    /// The byte length of the word character at `i` (a letter, digit or
    /// `_`, by Unicode class), or 0.
    fn wl(&self, i: usize) -> usize {
        match self.b.get(i) {
            Some(&c) if c < 0x80 => usize::from(c.is_ascii_alphanumeric() || c == b'_'),
            Some(_) => self
                .src
                .get(i..)
                .and_then(|s| s.chars().next())
                .filter(|c| c.is_alphanumeric())
                .map_or(0, char::len_utf8),
            None => 0,
        }
    }

    /// Like [`Self::wl`], but 0 for a digit: a character a name starts with.
    fn ws(&self, i: usize) -> usize {
        if self.b.get(i).is_some_and(u8::is_ascii_digit) {
            0
        } else {
            self.wl(i)
        }
    }

    fn word_end(&self, mut j: usize) -> usize {
        while let l @ 1.. = self.wl(j) {
            j += l;
        }
        j
    }

    fn push(&mut self, a: usize, b: usize, class: TokenClass) {
        if a < b {
            self.regions.push((a, b, Kind::Token(class)));
        }
    }

    fn run(&mut self) {
        let n = self.b.len();
        let mut i = 0;
        while i < n {
            // Text up to the next opening tag.
            let Some((tag, code)) = self.open_tag(i) else {
                self.regions.push((i, n, Kind::Text));
                self.outside.push((i, n));
                return;
            };
            if i < tag {
                self.regions.push((i, tag, Kind::Text));
            }
            self.push(tag, code, TokenClass::Punctuation);
            self.outside.push((i, code));
            i = self.code(code);
        }
    }

    /// The next opening tag at or after `i`: its start and its end.
    fn open_tag(&self, mut i: usize) -> Option<(usize, usize)> {
        let b = self.b;
        loop {
            let s = i + b.get(i..)?.windows(2).position(|w| w == b"<?")?;
            let after = s + 2;
            let space = |k: usize| b.get(k).is_none_or(u8::is_ascii_whitespace);
            if b.get(after..after + 3)
                .is_some_and(|w| w.eq_ignore_ascii_case(b"php"))
                && space(after + 3)
            {
                return Some((s, after + 3));
            }
            if b.get(after) == Some(&b'=') {
                return Some((s, after + 1));
            }
            if b.get(after).is_some_and(u8::is_ascii_whitespace) {
                return Some((s, after));
            }
            i = after;
        }
    }

    /// PHP code from `i` through its `?>` (or the end of the input);
    /// returns where the text after it starts.
    fn code(&mut self, mut i: usize) -> usize {
        let n = self.b.len();
        while i < n {
            if self.b[i] == b'?' && self.b.get(i + 1) == Some(&b'>') {
                self.push(i, i + 2, TokenClass::Punctuation);
                return i + 2;
            }
            i = self.step(i);
        }
        n
    }

    /// One lexeme (or space) at `i`, a character boundary below the input
    /// length; returns where the next one starts (always past `i`).
    fn step(&mut self, i: usize) -> usize {
        let b = self.b;
        let c = b[i];
        match c {
            b'#' if b.get(i + 1) == Some(&b'[') => {
                self.push(i, i + 1, TokenClass::Punctuation);
                i + 1
            }
            b'#' => self.line_comment(i),
            b'/' if b.get(i + 1) == Some(&b'/') => self.line_comment(i),
            b'/' if b.get(i + 1) == Some(&b'*') => self.block_comment(i),
            b'\'' => self.single(i),
            b'"' | b'`' => self.double(i, c),
            b'<' if b[i..].starts_with(b"<<<") => self.heredoc(i),
            b'$' => self.variable(i),
            _ if self.wl(i) > 0 => self.word(i),
            _ => i + self.char_len(i),
        }
    }

    /// `// ...` or `# ...` at `i`: to the end of its line or the `?>`
    /// before it.
    fn line_comment(&mut self, i: usize) -> usize {
        let b = self.b;
        let mut j = i + 1;
        while j < b.len() {
            match b[j] {
                b'\n' | b'\r' => break,
                b'?' if b.get(j + 1) == Some(&b'>') => break,
                _ => j += 1,
            }
        }
        self.push(i, trim_end(b, i, j), TokenClass::Comment);
        j
    }

    fn block_comment(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        let end = match b[i + 2..].windows(2).position(|w| w == b"*/") {
            Some(p) => i + 2 + p + 2,
            None => {
                self.error = true;
                n
            }
        };
        self.push(i, trim_end(b, i, end), TokenClass::Comment);
        end
    }

    /// The literal from `i` that ran to the end of the input unterminated.
    fn unterminated(&mut self, i: usize) -> usize {
        let n = self.b.len();
        self.error = true;
        self.push(i, trim_end(self.b, i, n), TokenClass::Literal);
        n
    }

    fn single(&mut self, i: usize) -> usize {
        let b = self.b;
        let mut j = i + 1;
        while j < b.len() {
            match b[j] {
                b'\\' => j += 2,
                b'\'' => {
                    self.push(i, j + 1, TokenClass::Literal);
                    return j + 1;
                }
                _ => j += 1,
            }
        }
        self.unterminated(i)
    }

    /// A `"..."` or `` `...` `` string at `i`.
    fn double(&mut self, i: usize, quote: u8) -> usize {
        let b = self.b;
        let mut j = i + 1;
        while j < b.len() {
            let c = b[j];
            if c == b'\\' {
                j += 2;
            } else if c == quote {
                self.push(i, j + 1, TokenClass::Literal);
                return j + 1;
            } else if !self.templates_off
                && ((c == b'{' && b.get(j + 1) == Some(&b'$'))
                    || (c == b'$' && b.get(j + 1) == Some(&b'{')))
            {
                // `{$expr}` or `${expr}`: its code starts after the `{`.
                let from = if c == b'{' { j + 1 } else { j + 2 };
                match self.template(from) {
                    Some(e) => j = e,
                    None => {
                        self.templates_off = true;
                        j += 1;
                    }
                }
            } else {
                j += 1;
            }
        }
        self.unterminated(i)
    }

    /// End (after the `}`) of the interpolation whose code starts at `j`,
    /// or `None` if it does not close (or is nested too deep, or one inside
    /// it failed). Its code is lexed as code is, and what it emits is
    /// dropped: the string holding it is one token.
    fn template(&mut self, mut j: usize) -> Option<usize> {
        if self.depth >= MAX_TEMPLATE_DEPTH {
            return None;
        }
        let (regions, vars, error) = (self.regions.len(), self.vars.len(), self.error);
        self.depth += 1;
        let b = self.b;
        let mut braces = 0usize;
        let mut end = None;
        while j < b.len() && !self.templates_off {
            match b[j] {
                b'{' => {
                    braces += 1;
                    j += 1;
                }
                b'}' if braces == 0 => {
                    end = Some(j + 1);
                    break;
                }
                b'}' => {
                    braces -= 1;
                    j += 1;
                }
                _ => j = self.step(j),
            }
        }
        self.depth -= 1;
        self.regions.truncate(regions);
        self.vars.truncate(vars);
        self.error = error;
        end
    }

    /// A heredoc or nowdoc at the `<<<` at `i`, else the `<<<` alone.
    fn heredoc(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        let mut k = i + 3;
        while k < n && (b[k] == b' ' || b[k] == b'\t') {
            k += 1;
        }
        let quote = b.get(k).copied().filter(|q| matches!(q, b'\'' | b'"'));
        if quote.is_some() {
            k += 1;
        }
        let label_start = k;
        if self.ws(k) == 0 {
            return i + 3;
        }
        k = self.word_end(k);
        let label = &b[label_start..k];
        if let Some(q) = quote {
            if b.get(k) != Some(&q) {
                return i + 3;
            }
            k += 1;
        }
        if !matches!(b.get(k), Some(b'\n' | b'\r')) {
            return i + 3;
        }
        // The body: through the first line whose first word is the label.
        let mut line = k;
        while line < n {
            // `line` is at a line break: step over it (`\r\n` is one).
            line += if b[line..].starts_with(b"\r\n") { 2 } else { 1 };
            let mut s = line;
            while s < n && (b[s] == b' ' || b[s] == b'\t') {
                s += 1;
            }
            if b[s..].starts_with(label) && self.wl(s + label.len()) == 0 {
                let end = s + label.len();
                self.push(i, end, TokenClass::Literal);
                return end;
            }
            line = s + b[s..]
                .iter()
                .position(|c| matches!(c, b'\n' | b'\r'))
                .unwrap_or(n - s);
        }
        self.unterminated(i)
    }

    /// `$name` at `i`, else the `$` alone (`$$name`, `${expr}`).
    fn variable(&mut self, i: usize) -> usize {
        self.push(i, i + 1, TokenClass::Punctuation);
        if self.ws(i + 1) == 0 {
            return i + 1;
        }
        let end = self.word_end(i + 1);
        self.vars.push((i, end));
        end
    }

    /// A word or number at `i`; `__halt_compiler();` ends the code.
    fn word(&mut self, i: usize) -> usize {
        let end = self.word_end(i);
        if self.depth == 0 && self.b[i..end].eq_ignore_ascii_case(b"__halt_compiler") {
            if let Some(data) = self.halt(end) {
                let b = self.b;
                let n = b.len();
                let start = data
                    + b[data..]
                        .iter()
                        .take_while(|c| c.is_ascii_whitespace())
                        .count();
                self.push(start, trim_end(b, start, n), TokenClass::Comment);
                return n;
            }
        }
        end
    }

    /// `();` or `() ?>` after `__halt_compiler` at `k`: where the data
    /// after it starts.
    fn halt(&mut self, mut k: usize) -> Option<usize> {
        let b = self.b;
        let blank = |k: &mut usize| {
            while b.get(*k).is_some_and(u8::is_ascii_whitespace) {
                *k += 1;
            }
        };
        blank(&mut k);
        if b.get(k) != Some(&b'(') {
            return None;
        }
        k += 1;
        blank(&mut k);
        if b.get(k) != Some(&b')') {
            return None;
        }
        k += 1;
        blank(&mut k);
        if b.get(k) == Some(&b';') {
            return Some(k + 1);
        }
        if b.get(k) == Some(&b'?') && b.get(k + 1) == Some(&b'>') {
            self.push(k, k + 2, TokenClass::Punctuation);
            return Some(k + 2);
        }
        None
    }
}

/// Line/column tracker over the source (columns in Unicode scalar values,
/// a BOM not counted, as in the shared tokenizer).
struct Pos<'a> {
    src: &'a str,
    i: usize,
    line: u32,
    col: u32,
}

impl Pos<'_> {
    fn advance(&mut self, to: usize) {
        for c in self.src[self.i..to].chars() {
            if c == '\n' {
                self.line += 1;
                self.col = 1;
            } else if c != '\u{feff}' {
                self.col += 1;
            }
        }
        self.i = to;
    }
}

/// The shared tokenizer over the gaps between `regions` (byte ranges on
/// character boundaries, in order): a token region is one token of its
/// class, a text region is tokenized with the markup dialect.
fn assemble(src: &str, regions: &[(usize, usize, Kind)]) -> Vec<TokenDecl> {
    let mut out = Vec::new();
    let mut pos = Pos {
        src,
        i: 0,
        line: 1,
        col: 1,
    };
    let slice = |out: &mut Vec<TokenDecl>, pos: &mut Pos, a: usize, b: usize, opts| {
        pos.advance(a);
        let (bl, bc) = (pos.line, pos.col);
        for mut t in tokenize_with(&src[a..b], opts) {
            shift(&mut t.span, a as u32, bl, bc);
            out.push(t);
        }
    };
    let mut gap_start = 0;
    let tail = (src.len(), src.len(), Kind::Text);
    for &(a, b, kind) in regions.iter().chain(std::iter::once(&tail)) {
        if gap_start < a {
            slice(&mut out, &mut pos, gap_start, a, PHP_TOKENIZER);
        }
        match kind {
            Kind::Text if a < b => slice(&mut out, &mut pos, a, b, TokenizerOptions::HTML),
            Kind::Token(class) if a < b => {
                pos.advance(a);
                let (sl, sc) = (pos.line, pos.col);
                pos.advance(b);
                out.push(TokenDecl {
                    text: src[a..b].to_string(),
                    class,
                    span: Span {
                        start: a as u32,
                        end: b as u32,
                        start_line: sl,
                        start_col: sc,
                        end_line: pos.line,
                        end_col: pos.col,
                    },
                });
            }
            _ => {}
        }
        gap_start = b;
    }
    out
}

/// Moves a span lexed from a slice starting at byte `base` (line `bl`,
/// column `bc` of the whole source) to whole-source coordinates.
fn shift(s: &mut Span, base: u32, bl: u32, bc: u32) {
    s.start += base;
    s.end += base;
    if s.start_line == 1 {
        s.start_col += bc - 1;
    }
    if s.end_line == 1 {
        s.end_col += bc - 1;
    }
    s.start_line += bl - 1;
    s.end_line += bl - 1;
}
