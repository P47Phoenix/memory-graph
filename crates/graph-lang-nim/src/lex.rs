//! Nim lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a comment, `#` or `##` to the end of its line, or a nesting
//!   `#[ ... ]#` or `##[ ... ]##`: one Comment;
//! - a string `"..."` on one line, a triple-quoted `"""..."""` (its last
//!   three quotes close it), or a raw string: a string directly after a
//!   name (`r"..."`, `fmt"..."`, `re"..."`), where `\` is no escape and `""`
//!   is a quote. One Literal, with the name before it a token of its own;
//! - a character `'x'`: one Literal;
//! - a number with its type suffix (`1'u8`, `2.5'f32`), which ends before a
//!   `..` range (`0..n`): one Literal.
//!
//! The backquotes of a quoted name (`` `+` ``) are one token each, with the
//! tokens of the name between them. A string open at the end of its line, or
//! a triple-quoted string or block comment that never closes, is a lexical
//! error; an open form takes the rest of its line or of the file, so lexing
//! is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::NIM_TOKENIZER;

/// Nim tokens and whether a form was left unterminated. A source code
/// template (see [`is_template`]) keeps the fallback tokens.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    if is_template(src) {
        return (graph_core::tokenizer::tokenize(src), false);
    }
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

/// Whether the file is text for the `stdtmpl` source code filter
/// (`#? stdtmpl | standard` on its first line), not Nim code.
pub fn is_template(src: &str) -> bool {
    let first = src.trim_start_matches('\u{feff}').lines().next();
    first.is_some_and(|l| l.starts_with("#?") && l.contains("stdtmpl"))
}

/// The form starting at `i`, if any: its end, token class and whether it
/// was well formed.
fn special(b: &[u8], i: usize) -> Option<(usize, TokenClass, bool)> {
    let after_name = i > 0 && ident_byte(b[i - 1]);
    Some(match b[i] {
        b'#' => {
            let (end, ok) = comment(b, i);
            (end, TokenClass::Comment, ok)
        }
        b'"' => {
            let (end, ok) = string(b, i, after_name);
            (end, TokenClass::Literal, ok)
        }
        b'\'' => match character(b, i) {
            Some(end) => (end, TokenClass::Literal, true),
            None => (i + 1, TokenClass::Punctuation, true),
        },
        b'`' => (i + 1, TokenClass::Punctuation, true),
        c if c.is_ascii_digit() && !after_name => (number(b, i), TokenClass::Literal, true),
        _ => return None,
    })
}

/// The comment at `i`: its end and whether it closed.
fn comment(b: &[u8], i: usize) -> (usize, bool) {
    let (open, close): (&[u8], &[u8]) = if b[i..].starts_with(b"##[") {
        (b"##[", b"]##")
    } else if b[i..].starts_with(b"#[") {
        (b"#[", b"]#")
    } else {
        return (line_end(b, i), true);
    };
    let mut depth = 1usize;
    let mut j = i + open.len();
    while j < b.len() {
        if b[j..].starts_with(open) {
            depth += 1;
            j += open.len();
        } else if b[j..].starts_with(close) {
            depth -= 1;
            j += close.len();
            if depth == 0 {
                return (j, true);
            }
        } else {
            j += 1;
        }
    }
    (b.len(), false)
}

/// The string whose first quote is at `i`: its end and whether it closed.
fn string(b: &[u8], i: usize, raw: bool) -> (usize, bool) {
    if b[i..].starts_with(b"\"\"\"") {
        let mut j = i + 3;
        while j < b.len() {
            if b[j..].starts_with(b"\"\"\"") && b.get(j + 3) != Some(&b'"') {
                return (j + 3, true);
            }
            j += 1;
        }
        return (b.len(), false);
    }
    let mut j = i + 1;
    while j < b.len() && b[j] != b'\n' {
        match b[j] {
            b'"' if raw && b.get(j + 1) == Some(&b'"') => j += 2,
            b'"' => return (j + 1, true),
            b'\\' if !raw && b.get(j + 1).is_some_and(|&c| c != b'\n') => j += 2,
            _ => j += 1,
        }
    }
    let end = if j > i + 1 && b[j - 1] == b'\r' {
        j - 1
    } else {
        j
    };
    (end, false)
}

/// End of the character literal at `i` (`'a'`, `'\n'`, `'\x41'`, `'\''`),
/// if it is one: a `'` also starts the suffix in a name such as `` `'big` ``.
fn character(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    match *b.get(j)? {
        b'\n' | b'\r' => return None,
        b'\\' => {
            j += 2;
            let n = b.get(j..)?.iter().take(8);
            j += n.take_while(|c| c.is_ascii_alphanumeric()).count();
        }
        _ => {
            j += 1;
            // The rest of a multi-byte character.
            while b.get(j).is_some_and(|&c| (0x80..0xc0).contains(&c)) {
                j += 1;
            }
        }
    }
    (b.get(j) == Some(&b'\'')).then_some(j + 1)
}

/// End of the number at `i`: a `.` belongs to it only before a digit (so
/// `0..n` and `1.foo` end at the `.`), a sign only after an exponent letter,
/// a `'` only before the letter of a suffix (`1'u8`).
fn number(b: &[u8], i: usize) -> usize {
    let radix = b[i] == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X' | b'b' | b'o'));
    let mut j = i + 1;
    let mut dot = false;
    let mut suffix = false;
    while j < b.len() {
        let next = b.get(j + 1).copied().unwrap_or(0);
        match b[j] {
            b'.' if !dot && !radix && !suffix && next.is_ascii_digit() => dot = true,
            b'+' | b'-'
                if !radix
                    && !suffix
                    && next.is_ascii_digit()
                    && matches!(b[j - 1], b'e' | b'E') => {}
            b'\'' if !suffix && next.is_ascii_alphabetic() => suffix = true,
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
            for mut t in tokenize_with(&src[gap_start..a], NIM_TOKENIZER) {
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
