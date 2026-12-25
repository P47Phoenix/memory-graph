//! Clojure and EDN lexing: the shared tokenizer between the forms it cannot
//! lex, which are found here first and emitted as one token each:
//!
//! - a comment, `;` or `#!` to the end of its line: one Comment;
//! - a string `"..."` or regex `#"..."`, over lines too: one Literal;
//! - a character `\a`, `\newline`, `\u0041`, `\(`, `\"`: one Literal;
//! - a number, with its ratio, base, exponent and suffix (`22/7`, `16rFF`,
//!   `1.5e-3`, `1N`): one Literal;
//! - the discard mark `#_`, a quote and a backquote: one Punctuation.
//!
//! A name is split at the characters that are no letter, digit, `_` or inner
//! `-`: `foo-bar!` is `foo-bar` and `!`, `str/join` is `str`, `/` and
//! `join`, so the bare words of a name are tokens.
//!
//! A string or regex that never closes takes the rest of the input and is a
//! lexical error, so lexing is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::CLOJURE_TOKENIZER;

/// Clojure or EDN tokens and whether a form was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let b = src.as_bytes();
    let mut regions = Vec::new();
    let mut error = false;
    let mut i = 0;
    while i < b.len() {
        match special(src, i) {
            Some((end, class, ok)) => {
                error |= !ok;
                regions.push((i, end, class));
                i = end;
            }
            None => i = word_end(src, i).max(i + 1),
        }
    }
    (assemble(src, &regions), error)
}

/// End of the word at `i`, which the shared tokenizer reads as one
/// identifier; `i` if none starts there.
fn word_end(src: &str, i: usize) -> usize {
    let Some(rest) = src.get(i..) else {
        return i;
    };
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut hyphen = false;
    for (p, c) in rest.char_indices() {
        if word(c) {
            hyphen = false;
        } else if c == '-' && p > 0 && !hyphen {
            hyphen = true;
        } else {
            return i + p - usize::from(hyphen);
        }
    }
    src.len() - usize::from(hyphen)
}

/// The form starting at `i`, if any: its end, token class and whether it
/// was well formed.
fn special(src: &str, i: usize) -> Option<(usize, TokenClass, bool)> {
    let b = src.as_bytes();
    let next = b.get(i + 1).copied();
    Some(match b[i] {
        b';' => (line_end(b, i), TokenClass::Comment, true),
        b'#' if next == Some(b'!') => (line_end(b, i), TokenClass::Comment, true),
        b'#' if next == Some(b'_') => (i + 2, TokenClass::Punctuation, true),
        b'#' if next == Some(b'"') => {
            let (end, ok) = quoted(b, i + 1);
            (end, TokenClass::Literal, ok)
        }
        b'"' => {
            let (end, ok) = quoted(b, i);
            (end, TokenClass::Literal, ok)
        }
        b'\\' => (character(src, i)?, TokenClass::Literal, true),
        b'\'' | b'`' => (i + 1, TokenClass::Punctuation, true),
        c if c.is_ascii_digit() => (number(b, i), TokenClass::Literal, true),
        _ => return None,
    })
}

/// End of the character at `i`: a `\` and any one character, or a word
/// (`\newline`, `\o101`).
fn character(src: &str, i: usize) -> Option<usize> {
    let rest = &src[i + 1..];
    let c = rest.chars().next().filter(|c| !matches!(c, '\n' | '\r'))?;
    let word = rest
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(rest.len());
    Some(i + 1 + word.max(c.len_utf8()))
}

/// End of the text quoted by the `"` at `i`, and whether it closed (`\`
/// escapes the next character).
fn quoted(b: &[u8], i: usize) -> (usize, bool) {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return (j + 1, true),
            _ => j += 1,
        }
    }
    (b.len(), false)
}

/// End of the number at `i`: a `.` or `/` belongs to it only before a digit,
/// a sign only after the `e` of a decimal number.
fn number(b: &[u8], i: usize) -> usize {
    let hex = matches!(b.get(i + 1), Some(b'x' | b'X'));
    let mut j = i + 1;
    while j < b.len() {
        let digit = b.get(j + 1).is_some_and(u8::is_ascii_digit);
        match b[j] {
            b'.' | b'/' if digit => {}
            b'+' | b'-' if digit && !hex && matches!(b[j - 1], b'e' | b'E') => {}
            c if c.is_ascii_alphanumeric() => {}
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
            for mut t in tokenize_with(&src[gap_start..a], CLOJURE_TOKENIZER) {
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
