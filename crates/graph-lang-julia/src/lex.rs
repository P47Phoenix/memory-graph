//! Julia lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a comment, `#` to the end of its line, or a nesting `#= ... =#`: one
//!   Comment;
//! - a string `"..."` or `"""..."""` (both may span lines) or a command
//!   `` `...` `` / ` ```...``` `, whole even when an interpolation `$(...)`
//!   inside it holds quotes, parentheses or other strings: one Literal;
//! - a string or command directly after a name (`r"..."i`, `raw"..."`),
//!   where `$` is text; the name before it is a token of its own, the flags
//!   after it are part of the Literal;
//! - a character `'x'`: one Literal; a `'` after a value (`A'`, `f(x)'`) is
//!   the adjoint operator, one Punctuation;
//! - a number, which ends before a name (`2x` is `2` and `x`), before a `:`
//!   or `..`, and holds its exponent's sign (`1.5e-3`): one Literal.
//!
//! Lexing is linear: interpolations nested more than
//! [`MAX_INTERPOLATION_DEPTH`] deep fail, and once one interpolation fails to
//! close later `$(` are text. An unterminated string, command, interpolation
//! or block comment is a lexical error.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::{ident_char, JULIA_TOKENIZER, KEYWORDS};

/// Deepest string-in-interpolation nesting lexed as one literal.
pub const MAX_INTERPOLATION_DEPTH: usize = 32;

/// Julia tokens and whether a form was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        off: false,
        error: false,
    };
    let mut regions = Vec::new();
    let mut i = 0;
    while i < lx.b.len() {
        match lx.special(i, 0) {
            Some((end, class, ok)) => {
                lx.error |= !ok;
                regions.push((i, end, class));
                i = end;
            }
            None => i += 1,
        }
    }
    (assemble(src, &regions), lx.error)
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    /// Interpolations are no longer looked for (one failed to close).
    off: bool,
    error: bool,
}

/// What stands directly before a quote.
#[derive(PartialEq)]
enum Before {
    /// A name: a string after it is raw, a `'` is an adjoint.
    Name,
    /// The end of another value: a `'` is an adjoint.
    Value,
    /// Anything else.
    Other,
}

impl Lexer<'_> {
    /// The form starting at `i`, if any: its end, token class and whether
    /// it was well formed. `depth` is the interpolation nesting.
    fn special(&mut self, i: usize, depth: usize) -> Option<(usize, TokenClass, bool)> {
        let b = self.b;
        Some(match b[i] {
            b'#' if b.get(i + 1) == Some(&b'=') => {
                let (end, ok) = nested_comment(b, i);
                (end, TokenClass::Comment, ok)
            }
            b'#' => (line_end(b, i), TokenClass::Comment, true),
            q @ (b'"' | b'`') => {
                let raw = self.before(i) == Before::Name;
                let (end, ok) = self.string(i, q, raw, depth);
                (end, TokenClass::Literal, ok)
            }
            b'\'' => match character(b, i).filter(|_| self.before(i) == Before::Other) {
                Some(end) => (end, TokenClass::Literal, true),
                None => (i + 1, TokenClass::Punctuation, true),
            },
            c if c.is_ascii_digit() && !(i > 0 && ident_byte(b[i - 1])) => {
                (number(b, i), TokenClass::Literal, true)
            }
            _ => return None,
        })
    }

    /// What stands directly before `i`. A keyword is no name (`return"x"`,
    /// `in'x'`), but `end` is a value (`a[end]'`, `A[1:end']`).
    fn before(&self, i: usize) -> Before {
        let Some(c) = self.src[..i].chars().next_back() else {
            return Before::Other;
        };
        match c {
            ')' | ']' | '}' | '\'' => return Before::Value,
            // `A.'` against the range `'a'..'z'`.
            '.' if !self.src[..i].ends_with("..") => return Before::Value,
            _ => {}
        }
        if !ident_char(c) {
            return Before::Other;
        }
        let longest = 1 + KEYWORDS.iter().map(|k| k.len()).max().unwrap_or(0);
        let n = self.b[..i]
            .iter()
            .rev()
            .take(longest)
            .take_while(|&&c| ident_byte(c))
            .count();
        let word = &self.b[i - n..i];
        if word == b"end" {
            Before::Value
        } else if KEYWORDS.iter().any(|k| k.as_bytes() == word) || word == b"in" || word == b"isa" {
            Before::Other
        } else {
            Before::Name
        }
    }

    /// The string or command whose first `q` is at `i`: its end and whether
    /// it closed. A `raw` one has no interpolations, but may have flags.
    fn string(&mut self, i: usize, q: u8, raw: bool, depth: usize) -> (usize, bool) {
        let b = self.b;
        let triple = |j: usize| b[j..].starts_with(&[q, q, q]);
        let multi = triple(i);
        let mut j = if multi { i + 3 } else { i + 1 };
        while j < b.len() {
            match b[j] {
                b'\\' => j += 2,
                b'$' if !raw && !self.off && b.get(j + 1) == Some(&b'(') => {
                    match self.interpolation(j + 2, depth) {
                        Some(end) => j = end,
                        None => {
                            // Never closes: `$(` is text from here on.
                            self.off = true;
                            self.error = true;
                            j += 2;
                        }
                    }
                }
                c if c == q && (!multi || triple(j)) => {
                    j += if multi { 3 } else { 1 };
                    if raw {
                        let flags = b[j..].iter().take_while(|c| c.is_ascii_alphanumeric());
                        j += flags.count();
                    }
                    return (j, true);
                }
                _ => j += 1,
            }
        }
        (b.len(), false)
    }

    /// End (after the `)`) of the interpolation whose code starts at `j`,
    /// or `None` if it does not close (or is nested too deep).
    fn interpolation(&mut self, mut j: usize, depth: usize) -> Option<usize> {
        if depth >= MAX_INTERPOLATION_DEPTH {
            return None;
        }
        let b = self.b;
        let mut parens = 1usize;
        while j < b.len() {
            if let Some((end, _, ok)) = self.special(j, depth + 1) {
                if !ok {
                    return None;
                }
                j = end;
                continue;
            }
            match b[j] {
                b'(' => parens += 1,
                b')' => {
                    parens -= 1;
                    if parens == 0 {
                        return Some(j + 1);
                    }
                }
                _ => {}
            }
            j += 1;
        }
        None
    }
}

/// A nesting `#= ... =#` comment at `i`: its end and whether it closed.
fn nested_comment(b: &[u8], i: usize) -> (usize, bool) {
    let mut depth = 0usize;
    let mut j = i;
    while j + 1 < b.len() {
        if b[j] == b'#' && b[j + 1] == b'=' {
            depth += 1;
            j += 2;
        } else if b[j] == b'=' && b[j + 1] == b'#' {
            depth -= 1;
            j += 2;
            if depth == 0 {
                return (j, true);
            }
        } else {
            j += 1;
        }
    }
    (b.len(), false)
}

/// End of the character literal at `i` (`'a'`, `'\n'`, `'\u2200'`, `'''`),
/// if it is one.
fn character(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    match *b.get(j)? {
        b'\\' => {
            j += 2;
            let n = b.get(j..)?.iter().take(16);
            j += n
                .take_while(|c| c.is_ascii_alphanumeric() || **c == b'\\')
                .count();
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

/// End of the number at `i`. A `.` belongs to it only before a digit, a sign
/// only in an exponent; a name after it is a factor (`2x`, `3im`).
fn number(b: &[u8], i: usize) -> usize {
    let at = |j: usize| b.get(j).copied().unwrap_or(0);
    let run = |mut j: usize, digit: fn(&u8) -> bool| {
        while digit(&at(j)) || (at(j) == b'_' && digit(&at(j + 1))) {
            j += 1;
        }
        j
    };
    // The exponent at `j`, if one is there.
    let exponent = |j: usize, letters: &[u8]| {
        let s = j + 1 + usize::from(matches!(at(j + 1), b'+' | b'-'));
        if letters.contains(&at(j)) && at(s).is_ascii_digit() {
            run(s, u8::is_ascii_digit)
        } else {
            j
        }
    };
    let radix = at(i + 1);
    if b[i] == b'0' && matches!(radix, b'x' | b'b' | b'o') && at(i + 2).is_ascii_hexdigit() {
        let mut j = run(i + 2, u8::is_ascii_hexdigit);
        if radix == b'x' {
            if at(j) == b'.' && at(j + 1).is_ascii_hexdigit() {
                j = run(j + 1, u8::is_ascii_hexdigit);
            }
            j = exponent(j, b"p");
        }
        return j;
    }
    let mut j = run(i, u8::is_ascii_digit);
    if at(j) == b'.' && at(j + 1).is_ascii_digit() {
        j = run(j + 1, u8::is_ascii_digit);
    }
    exponent(j, b"eEf")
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
            for mut t in tokenize_with(&src[gap_start..a], JULIA_TOKENIZER) {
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
