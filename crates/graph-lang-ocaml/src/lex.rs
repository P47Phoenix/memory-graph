//! OCaml lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a nesting comment `(* ... *)`, in which strings and characters count as
//!   in OCaml's own lexer (`(* "*)" *)` is one comment), and the `#!` line
//!   of a script: one Comment;
//! - a string `"..."` (it may span lines) or a quoted string `{|...|}`,
//!   `{id|...|id}`, `{%ext|...|}`: one Literal;
//! - a character `'a'`, `'\''`, `'"'`, `'\065'`: one Literal; the `'` of a
//!   type variable (`'a`) and the backquote of a variant tag are one
//!   Punctuation, a `'` in a name (`x'`) is part of it;
//! - a number, with its `.`, exponent and suffix (`1.`, `1.5e-3`, `0xFFl`):
//!   one Literal;
//! - `;;`: one Punctuation;
//! - a raw identifier (`\#type`): one Identifier.
//!
//! An unterminated string or comment takes the rest of the input and is a
//! lexical error, so lexing is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::OCAML_TOKENIZER;

/// OCaml tokens and whether a form was left unterminated.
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

/// End of the name at `i`; `i` if none starts there.
fn word_end(src: &str, i: usize) -> usize {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    match src.get(i..) {
        Some(rest) if rest.starts_with(word) => {
            i + rest.find(|c| !word(c) && c != '\'').unwrap_or(rest.len())
        }
        _ => i,
    }
}

/// The form starting at `i`, if any: its end, token class and whether it
/// was well formed.
fn special(src: &str, i: usize) -> Option<(usize, TokenClass, bool)> {
    let b = src.as_bytes();
    let next = b.get(i + 1).copied();
    Some(match b[i] {
        b'(' if next == Some(b'*') => {
            let (end, ok) = comment(src, i);
            (end, TokenClass::Comment, ok)
        }
        b'#' if next == Some(b'!') && (i == 0 || &b[..i] == b"\xef\xbb\xbf") => {
            (line_end(b, i), TokenClass::Comment, true)
        }
        b';' if next == Some(b';') => (i + 2, TokenClass::Punctuation, true),
        b'\'' => match character(src, i) {
            Some(end) => (end, TokenClass::Literal, true),
            None => (i + 1, TokenClass::Punctuation, true),
        },
        b'`' => (i + 1, TokenClass::Punctuation, true),
        b'\\' if next == Some(b'#') => {
            let end = word_end(src, i + 2);
            if end == i + 2 || b[i + 2].is_ascii_digit() {
                return None;
            }
            (end, TokenClass::Identifier, true)
        }
        b'"' | b'{' => {
            let (end, ok) = string(src, i)?;
            (end, TokenClass::Literal, ok)
        }
        c if c.is_ascii_digit() => (number(b, i), TokenClass::Literal, true),
        _ => return None,
    })
}

/// The comment at `i`: its end and whether it closed.
fn comment(src: &str, i: usize) -> (usize, bool) {
    let b = src.as_bytes();
    let mut depth = 0usize;
    let mut j = i;
    while j < b.len() {
        let next = b.get(j + 1).copied();
        match b[j] {
            b'(' if next == Some(b'*') => {
                depth += 1;
                j += 2;
            }
            b'*' if next == Some(b')') => {
                depth -= 1;
                j += 2;
                if depth == 0 {
                    return (j, true);
                }
            }
            b'"' | b'{' => match string(src, j) {
                Some((_, false)) => return (b.len(), false),
                Some((end, true)) => j = end,
                None => j += 1,
            },
            b'\'' => j = character(src, j).unwrap_or(j + 1),
            _ => j = word_end(src, j).max(j + 1),
        }
    }
    (b.len(), false)
}

/// The string or quoted string at `i`, if one is there: its end and whether
/// it closed.
fn string(src: &str, i: usize) -> Option<(usize, bool)> {
    let b = src.as_bytes();
    let mut j = i + 1;
    if b[i] == b'"' {
        while j < b.len() {
            match b[j] {
                b'\\' => j += 2,
                b'"' => return Some((j + 1, true)),
                _ => j += 1,
            }
        }
        return Some((b.len(), false));
    }
    let run = |j: usize, f: fn(u8) -> bool| j + b[j..].iter().take_while(|&&c| f(c)).count();
    if b.get(j) == Some(&b'%') {
        // `{%ext|`, `{%%ext.name id|`
        j += 1 + usize::from(b.get(j + 1) == Some(&b'%'));
        let name = run(j, |c| ident_byte(c) || c == b'.' || c == b'\'');
        if name == j {
            return None;
        }
        j = run(name, |c| c.is_ascii_whitespace());
    }
    let id = j;
    j = run(j, |c| c.is_ascii_lowercase() || c == b'_' || c >= 0x80);
    // An identifier is lowercase, in any script: `(* {Été| *)` opens nothing.
    if b.get(j) != Some(&b'|') || src[id..j].contains(char::is_uppercase) {
        return None;
    }
    let id = &b[id..j];
    j += 1;
    while j < b.len() {
        if b[j] == b'|' && b[j + 1..].starts_with(id) && b.get(j + 1 + id.len()) == Some(&b'}') {
            return Some((j + id.len() + 2, true));
        }
        j += 1;
    }
    Some((b.len(), false))
}

/// End of the character at `i`, if it is one and not the start of a type
/// variable.
fn character(src: &str, i: usize) -> Option<usize> {
    let b = src.as_bytes();
    let c = src[i + 1..].chars().next()?;
    let end = match c {
        '\'' | '\n' | '\r' => return None,
        '\\' => {
            let n = match b.get(i + 2)? {
                b'0'..=b'9' | b'x' => 3,
                b'o' => 4,
                _ => 1,
            };
            let escape = b.get(i + 3..i + 2 + n)?;
            if !escape.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            i + 2 + n
        }
        c => i + 1 + c.len_utf8(),
    };
    (b.get(end) == Some(&b'\'')).then_some(end + 1)
}

/// End of the number at `i`: one `.` belongs to it, a sign only in an
/// exponent.
fn number(b: &[u8], i: usize) -> usize {
    let hex = b[i] == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X'));
    let mut j = i + 1;
    let mut dot = false;
    while j < b.len() {
        match b[j] {
            b'.' if !dot => dot = true,
            b'+' | b'-'
                if b.get(j + 1).is_some_and(u8::is_ascii_digit)
                    && match b[j - 1] {
                        b'e' | b'E' => !hex,
                        b'p' | b'P' => hex,
                        _ => false,
                    } => {}
            c if c.is_ascii_alphanumeric() || c == b'_' => {}
            _ => break,
        }
        j += 1;
    }
    j
}

/// A byte that can be part of an identifier.
fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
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
            for mut t in tokenize_with(&src[gap_start..a], OCAML_TOKENIZER) {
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
