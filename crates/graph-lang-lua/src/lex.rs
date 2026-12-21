//! Lua lexing: the shared tokenizer between the forms it cannot lex, which
//! are found here first and emitted as one token each:
//!
//! - a short string `"..."` or `'...'` (backslash escapes, `\z` skipping the
//!   whitespace after it, `\` before a line break continuing the string):
//!   one Literal;
//! - a long string `[[...]]`, `[==[...]==]` (any level): one Literal;
//! - a long comment `--[[...]]`, `--[==[...]==]`, a line comment `--...`
//!   and a first-line `#!` line: one Comment each;
//! - a backtick (not Lua): one Punctuation, so the shared tokenizer never
//!   reads it as a quote.
//!
//! Lua's lexical grammar is unambiguous: `[[` always opens a long string and
//! `--` always starts a comment. An unterminated string, long string or long
//! comment is a lexical error. Lexing is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::LUA_TOKENIZER;

/// Lua tokens and whether a form was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let b = src.as_bytes();
    let mut regions = Vec::new();
    let mut error = false;
    let mut i = 0;
    let bom = if src.starts_with('\u{feff}') { 3 } else { 0 };
    if b[bom..].starts_with(b"#!") {
        let end = comment_end(b, bom);
        regions.push((bom, end, TokenClass::Comment));
        i = end;
    }
    while i < b.len() {
        let (end, class, ok) = match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => match long_open(b, i + 2) {
                Some((level, body)) => {
                    let (end, ok) = long_close(b, body, level);
                    (end, TokenClass::Comment, ok)
                }
                None => (comment_end(b, i), TokenClass::Comment, true),
            },
            b'[' => match long_open(b, i) {
                Some((level, body)) => {
                    let (end, ok) = long_close(b, body, level);
                    (end, TokenClass::Literal, ok)
                }
                None => {
                    i += 1;
                    continue;
                }
            },
            b'"' | b'\'' => {
                let (end, ok) = short_string(b, i);
                (end, TokenClass::Literal, ok)
            }
            b'`' => (i + 1, TokenClass::Punctuation, true),
            _ => {
                i += 1;
                continue;
            }
        };
        error |= !ok;
        regions.push((i, end, class));
        i = end;
    }
    (assemble(src, &regions), error)
}

/// End of a line comment starting at `i`: before its `\n` or `\r` (Lua
/// ends a line at either), or the input end.
fn comment_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n' || c == b'\r')
        .map_or(b.len(), |p| i + p)
}

/// A long bracket opening at `i` (`[`, any number of `=`, `[`): its level
/// and where its body starts.
fn long_open(b: &[u8], i: usize) -> Option<(usize, usize)> {
    if b.get(i) != Some(&b'[') {
        return None;
    }
    let level = b[i + 1..].iter().take_while(|&&c| c == b'=').count();
    (b.get(i + 1 + level) == Some(&b'[')).then_some((level, i + level + 2))
}

/// End (after the closing bracket) of a long bracket of `level` whose body
/// starts at `j`, and whether it closed. Linear: each `]` looks only at the
/// `=` run right after it.
fn long_close(b: &[u8], mut j: usize, level: usize) -> (usize, bool) {
    while j < b.len() {
        if b[j] == b']' {
            let eq = b[j + 1..]
                .iter()
                .take(level)
                .take_while(|&&c| c == b'=')
                .count();
            if eq == level && b.get(j + 1 + level) == Some(&b']') {
                return (j + level + 2, true);
            }
            j += 1 + eq;
        } else {
            j += 1;
        }
    }
    (b.len(), false)
}

/// A short string whose quote is at `q`: its end and whether it closed. An
/// unescaped line break ends it unterminated (before the break).
fn short_string(b: &[u8], q: usize) -> (usize, bool) {
    let quote = b[q];
    let mut j = q + 1;
    while j < b.len() {
        match b[j] {
            c if c == quote => return (j + 1, true),
            b'\n' | b'\r' => return (j, false),
            b'\\' => match b.get(j + 1) {
                Some(b'z') => {
                    j += 2;
                    while j < b.len() && b[j].is_ascii_whitespace() {
                        j += 1;
                    }
                }
                Some(b'\r') if b.get(j + 2) == Some(&b'\n') => j += 3,
                Some(b'\n') if b.get(j + 2) == Some(&b'\r') => j += 3,
                Some(_) => j += 2,
                None => j += 1,
            },
            _ => j += 1,
        }
    }
    (b.len(), false)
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
            for mut t in tokenize_with(&src[gap_start..a], LUA_TOKENIZER) {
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
