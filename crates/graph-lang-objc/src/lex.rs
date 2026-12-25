//! Objective-C lexing: the shared tokenizer between the forms it cannot
//! lex, which are found here first and emitted as one token each:
//!
//! - strings `"..."` (on one line, or continued with a backslash at its
//!   end): one Literal; the `@` of `@"..."` stays its own token, as the
//!   fallback tokenizer has it;
//! - character literals, also of several characters (`'TEXT'`): one
//!   Literal;
//! - C++ raw strings `R"x(...)x"` and numbers with digit separators
//!   (`1'000`): one Literal;
//! - comments `// ...` (which a backslash at the end of the line continues)
//!   and `/* ... */`: one Comment each.
//!
//! A quote that does not close on its line (prose in an `#error` line or an
//! `#if 0` block) is one Punctuation, a raw string that does not close is
//! plain tokens. The one lexical error is an unterminated `/*`. Lexing is
//! linear.
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Span, TokenClass, TokenDecl};

/// Bytes a character literal may take.
const MAX_CHAR: usize = 16;

/// Objective-C tokens of `src`, and whether a `/*` was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        regions: Vec::new(),
        error: false,
        budget: 4 * src.len() + 65_536,
        unclosed: Vec::new(),
    };
    let mut i = 0;
    while i < lx.b.len() {
        i = lx.step(i);
    }
    (assemble(src, &lx.regions), lx.error)
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    regions: Vec<(usize, usize, TokenClass)>,
    error: bool,
    /// Bytes failed raw strings may still read.
    budget: usize,
    /// The offsets a failed string passed through, a bit each: a later one
    /// that gets to one of them does not close either.
    unclosed: Vec<u64>,
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// The end of the line holding `i`: its line break, or the input end.
pub(crate) fn line_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n' || c == b'\r')
        .map_or(b.len(), |p| i + p)
}

/// The end of the `//` comment at `i`: a backslash right before a line
/// break continues it.
pub(crate) fn line_comment(b: &[u8], i: usize) -> usize {
    let mut end = line_end(b, i);
    while end < b.len() && b[end - 1] == b'\\' {
        let next = end + if b[end..].starts_with(b"\r\n") { 2 } else { 1 };
        end = line_end(b, next);
    }
    end
}

/// The end of the `/*` comment at `i`, if it closes.
pub(crate) fn block_comment(b: &[u8], i: usize) -> Option<usize> {
    let from = i + 2;
    let p = b[from..].windows(2).position(|w| w == b"*/")?;
    Some(from + p + 2)
}

impl Lexer<'_> {
    fn push(&mut self, a: usize, b: usize, class: TokenClass) -> usize {
        self.regions.push((a, b, class));
        b
    }

    /// `end` before the whitespace that ends `[i, end)`.
    fn trimmed(&self, i: usize, end: usize) -> usize {
        self.src.get(i..end).map_or(end, |s| i + s.trim_end().len())
    }

    /// One lexeme (or one byte of plain code) at `i`; returns where the
    /// next one starts.
    fn step(&mut self, i: usize) -> usize {
        let b = self.b;
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                let end = line_comment(b, i);
                let last = self.trimmed(i, end);
                self.push(i, last, TokenClass::Comment);
                end
            }
            b'/' if b.get(i + 1) == Some(&b'*') => match block_comment(b, i) {
                Some(end) => self.push(i, end, TokenClass::Comment),
                None => {
                    self.error = true;
                    let last = self.trimmed(i, b.len());
                    self.push(i, last, TokenClass::Comment);
                    b.len()
                }
            },
            b'"' => match self.string(i) {
                Some(end) => self.push(i, end, TokenClass::Literal),
                None => self.push(i, i + 1, TokenClass::Punctuation),
            },
            b'\'' => match self.character(i) {
                Some(end) => self.push(i, end, TokenClass::Literal),
                None => self.push(i, i + 1, TokenClass::Punctuation),
            },
            b'`' => self.push(i, i + 1, TokenClass::Punctuation),
            c if is_word(c) => {
                let mut end = i + 1;
                while end < b.len() && is_word(b[end]) {
                    end += 1;
                }
                if c.is_ascii_digit() {
                    return self.number(i, end);
                }
                let raw = matches!(&b[i..end], b"R" | b"LR" | b"uR" | b"UR" | b"u8R")
                    && b.get(end) == Some(&b'"');
                match raw.then(|| self.raw_string(end)).flatten() {
                    Some(close) => self.push(i, close, TokenClass::Literal),
                    None => end,
                }
            }
            _ => i + 1,
        }
    }

    /// End of the string whose opening quote is at `i`. What a scan finds
    /// from an offset on depends on the offset only, so no offset is part of
    /// two failed scans, and `\"\"\"...` stays linear.
    fn string(&mut self, i: usize) -> Option<usize> {
        let end = self.string_end(i);
        if end.is_none() {
            let b = self.b;
            self.unclosed.resize(b.len() / 64 + 1, 0);
            let mut j = i + 1;
            while j < b.len() && !matches!(b[j], b'\n' | b'\r') && !self.is_unclosed(j) {
                self.unclosed[j / 64] |= 1 << (j % 64);
                j = self.string_step(j);
            }
        }
        end
    }

    fn is_unclosed(&self, j: usize) -> bool {
        self.unclosed
            .get(j / 64)
            .is_some_and(|w| w >> (j % 64) & 1 == 1)
    }

    /// Where the character of a string after the one at `j` starts.
    fn string_step(&self, j: usize) -> usize {
        match self.b[j] {
            b'\\' if self.b[j + 1..].starts_with(b"\r\n") => j + 3,
            b'\\' => j + 2,
            _ => j + 1,
        }
    }

    fn string_end(&self, i: usize) -> Option<usize> {
        let b = self.b;
        let mut j = i + 1;
        while j < b.len() && !self.is_unclosed(j) {
            match b[j] {
                b'"' => return Some(j + 1),
                b'\n' | b'\r' => return None,
                _ => j = self.string_step(j),
            }
        }
        None
    }

    /// End of the character literal at `i`: not empty, short, on one line.
    fn character(&self, i: usize) -> Option<usize> {
        let b = self.b;
        let stop = b.len().min(i + MAX_CHAR);
        let mut j = i + 1;
        while j < stop {
            match b[j] {
                b'\\' => j += 2,
                b'\'' => return (j > i + 1).then_some(j + 1),
                b'\n' | b'\r' => return None,
                _ => j += 1,
            }
        }
        None
    }

    /// The number `[i, end)`, with its digit separators.
    fn number(&mut self, i: usize, mut end: usize) -> usize {
        let b = self.b;
        let plain = end;
        while b.get(end) == Some(&b'\'') && b.get(end + 1).is_some_and(u8::is_ascii_hexdigit) {
            let mut j = end + 1;
            while j < b.len() && is_word(b[j]) && b[j] < 0x80 {
                j += 1;
            }
            // `1'a'` is not one: a separator is followed by digits only.
            if b.get(j) == Some(&b'\'') && !b.get(j + 1).is_some_and(u8::is_ascii_hexdigit) {
                break;
            }
            end = j;
        }
        if end == plain {
            return end;
        }
        self.push(i, end, TokenClass::Literal)
    }

    /// End of the raw string whose quote is at `q`: `"x(` ... `)x"`.
    fn raw_string(&mut self, q: usize) -> Option<usize> {
        if self.budget == 0 {
            return None;
        }
        let b = self.b;
        let open = q + 1 + b[q + 1..].iter().take(17).position(|&c| c == b'(')?;
        let delimiter = &b[q + 1..open];
        if delimiter
            .iter()
            .any(|&c| c.is_ascii_whitespace() || matches!(c, b')' | b'\\' | b'"'))
        {
            return None;
        }
        let mut close = vec![b')'];
        close.extend_from_slice(delimiter);
        close.push(b'"');
        match b[open..].windows(close.len()).position(|w| w == close) {
            Some(p) => Some(open + p + close.len()),
            None => {
                self.budget = self.budget.saturating_sub(b.len() - q);
                None
            }
        }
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
        for c in self.src.get(self.i..to).unwrap_or_default().chars() {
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
/// character boundaries, in order), each region one token of its class.
fn assemble(src: &str, regions: &[(usize, usize, TokenClass)]) -> Vec<TokenDecl> {
    let mut out = Vec::new();
    let mut pos = Pos {
        src,
        i: 0,
        line: 1,
        col: 1,
    };
    let mut gap_start = 0;
    let tail = (src.len(), src.len(), TokenClass::Literal);
    for &(a, b, class) in regions.iter().chain(std::iter::once(&tail)) {
        if gap_start < a {
            let (bl, bc) = (pos.line, pos.col);
            let gap = src.get(gap_start..a).unwrap_or_default();
            for mut t in tokenize_with(gap, TokenizerOptions::DEFAULT) {
                shift(&mut t.span, gap_start as u32, bl, bc);
                out.push(t);
            }
            pos.advance(a);
        }
        if a < b {
            let (sl, sc) = (pos.line, pos.col);
            pos.advance(b);
            out.push(TokenDecl {
                text: src.get(a..b).unwrap_or_default().to_string(),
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
