//! Zig lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a comment, `//`, `///` or `//!`, to the end of its line: one Comment
//!   (Zig has no block comments);
//! - a string `"..."` or character `'...'` on one line: one Literal;
//! - a line of a multi-line string, `\\` to the end of the line: one Literal
//!   per line, as in Zig's own tokenizer;
//! - a quoted name `@"..."`: one Identifier;
//! - a number, which ends before a `..` range (`0..len`) and holds its
//!   exponent's sign (`1.5e-3`): one Literal.
//!
//! A string, character or quoted name still open at the end of its line is
//! a lexical error. Every form ends on its line, and one left open takes the
//! rest of the line, so lexing is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::ZIG_TOKENIZER;

/// Zig (or ZON) tokens and whether a form was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let b = src.as_bytes();
    let mut regions = Vec::new();
    let mut error = false;
    let mut i = 0;
    while i < b.len() {
        match special(b, i) {
            Some((end, class, ok)) => {
                error |= !ok;
                regions.push((i, end, class));
                i = end;
            }
            None => i += 1,
        }
    }
    (assemble(src, &regions), error)
}

/// The form starting at `i`, if any: its end, token class and whether it
/// was well formed.
fn special(b: &[u8], i: usize) -> Option<(usize, TokenClass, bool)> {
    let next = b.get(i + 1).copied();
    Some(match b[i] {
        b'/' if next == Some(b'/') => (line_end(b, i), TokenClass::Comment, true),
        b'\\' if next == Some(b'\\') => (line_end(b, i), TokenClass::Literal, true),
        q @ (b'"' | b'\'') => {
            let (end, ok) = quoted(b, i, q);
            (end, TokenClass::Literal, ok)
        }
        b'@' if next == Some(b'"') => {
            let (end, ok) = quoted(b, i + 1, b'"');
            (end, TokenClass::Identifier, ok)
        }
        // Not Zig; the shared tokenizer would read a string to the next one.
        b'`' => (i + 1, TokenClass::Punctuation, true),
        c if c.is_ascii_digit() && !(i > 0 && ident_byte(b[i - 1])) => {
            (number(b, i), TokenClass::Literal, true)
        }
        _ => return None,
    })
}

/// End of the text quoted by the `q` at `i`, and whether it closed on its
/// line (`\` escapes the next character).
fn quoted(b: &[u8], i: usize, q: u8) -> (usize, bool) {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\n' => break,
            b'\\' if b.get(j + 1).is_some_and(|&c| c != b'\n') => j += 2,
            c if c == q => return (j + 1, true),
            _ => j += 1,
        }
    }
    let end = j.min(b.len());
    let end = if end > i + 1 && b[end - 1] == b'\r' {
        end - 1
    } else {
        end
    };
    (end, false)
}

/// End of the number at `i`: a `.` belongs to it only before a digit (so
/// `0..n` and `1.foo` end at the `.`), a sign only after an exponent letter.
fn number(b: &[u8], i: usize) -> usize {
    let hex = b[i] == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X'));
    let mut j = i + 1;
    let mut dot = false;
    while j < b.len() {
        let next = b.get(j + 1).copied().unwrap_or(0);
        match b[j] {
            b'.' if !dot && (next.is_ascii_digit() || (hex && next.is_ascii_hexdigit())) => {
                dot = true;
            }
            b'+' | b'-'
                if next.is_ascii_digit()
                    && (matches!(b[j - 1], b'p' | b'P')
                        || (!hex && matches!(b[j - 1], b'e' | b'E'))) => {}
            c if c.is_ascii_alphanumeric() || c == b'_' => {}
            _ => break,
        }
        j += 1;
    }
    j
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
            for mut t in tokenize_with(&src[gap_start..a], ZIG_TOKENIZER) {
                shift(&mut t.span, gap_start as u32, bl, bc);
                out.push(t);
            }
            pos.advance(a);
        }
        if a < b {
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

/// End (exclusive) of the text of the line holding `i`: its `\n` (or the
/// input end), less a `\r` before it.
fn line_end(b: &[u8], i: usize) -> usize {
    let e = b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |p| i + p);
    if e > i && b[e - 1] == b'\r' {
        e - 1
    } else {
        e
    }
}

/// A byte that can be part of an identifier (or of a non-ASCII character,
/// which the shared tokenizer handles).
fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}
