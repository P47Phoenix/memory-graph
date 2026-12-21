//! Dart lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a string, `'...'`, `"..."`, `'''...'''` or `"""..."""`, whole even
//!   when an interpolation `${...}` inside it holds quotes, braces or other
//!   strings (`'${m['k']}'`), and a raw string `r'...'` (no escapes, no
//!   interpolation): one Literal;
//! - a block comment, which nests (`/* a /* b */ c */`): one Comment, and
//!   a line comment `//` (and `///`): one Comment;
//! - an identifier holding `$` (`_$UserFromJson`, `$x`): one Identifier
//!   (the shared tokenizer would split it at the `$`).
//!
//! Lexing is linear: interpolations nested more than
//! [`MAX_INTERPOLATION_DEPTH`] deep fail, and once one interpolation fails
//! to close, later `${` are text. An unterminated string, interpolation or
//! comment is a lexical error.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::DART_TOKENIZER;

/// Deepest string-in-interpolation nesting lexed as one literal.
pub const MAX_INTERPOLATION_DEPTH: usize = 32;

/// Dart tokens and whether a form was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let mut lx = Lexer {
        b: src.as_bytes(),
        off: false,
        error: false,
    };
    let mut regions = Vec::new();
    let mut i = 0;
    while i < lx.b.len() {
        match lx.special(i, 0) {
            Ok((end, class, ok)) => {
                lx.error |= !ok;
                regions.push((i, end, class));
                i = end;
            }
            Err(skip) => i += skip,
        }
    }
    (assemble(src, &regions), lx.error)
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
/// ASCII boundaries, in order), each region one token of its class.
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
            for mut t in tokenize_with(&src[gap_start..a], DART_TOKENIZER) {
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

struct Lexer<'a> {
    b: &'a [u8],
    /// Interpolations are no longer looked for (one failed to close).
    off: bool,
    error: bool,
}

/// End (exclusive) of the line holding `i`: its `\n`, or the input end.
fn line_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |p| i + p)
}

/// A nesting `/* ... */` comment at `i`: its end and whether it closed.
pub(crate) fn nested_comment(b: &[u8], i: usize) -> (usize, bool) {
    let mut depth = 0usize;
    let mut j = i;
    while j + 1 < b.len() {
        if b[j] == b'/' && b[j + 1] == b'*' {
            depth += 1;
            j += 2;
        } else if b[j] == b'*' && b[j + 1] == b'/' {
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

/// A byte that can be part of a Dart identifier (or of a non-ASCII
/// character, which the shared tokenizer handles).
fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

impl Lexer<'_> {
    /// The form starting at `i`, if any: its end, token class and whether
    /// it was well formed. `depth` is the interpolation nesting. `Err` is
    /// how far to skip past a run that starts no form (an identifier
    /// without `$`), so a long run is not rescanned from every position.
    fn special(&mut self, i: usize, depth: usize) -> Result<(usize, TokenClass, bool), usize> {
        let b = self.b;
        let next = b.get(i + 1).copied();
        let prev_ident = i > 0 && ident_byte(b[i - 1]);
        Ok(match b[i] {
            b'/' if next == Some(b'/') => (line_end(b, i), TokenClass::Comment, true),
            b'/' if next == Some(b'*') => {
                let (end, ok) = nested_comment(b, i);
                (end, TokenClass::Comment, ok)
            }
            b'"' | b'\'' => {
                let (end, ok) = self.string(i, false, depth);
                (end, TokenClass::Literal, ok)
            }
            b'r' if !prev_ident && matches!(next, Some(b'"' | b'\'')) => {
                let (end, ok) = self.string(i + 1, true, depth);
                (end, TokenClass::Literal, ok)
            }
            c if !prev_ident && (c.is_ascii_alphabetic() || c == b'_' || c == b'$') => {
                // An identifier holding `$` (`_$FooFromJson`) is one token.
                let n = b[i..].iter().take_while(|&&c| ident_byte(c)).count();
                if b[i..i + n].contains(&b'$') && !b[i..i + n].iter().any(|&c| c >= 0x80) {
                    (i + n, TokenClass::Identifier, true)
                } else {
                    return Err(n);
                }
            }
            _ => return Err(1),
        })
    }

    /// The string whose opening quote is at `q` (raw: no escapes and no
    /// interpolation): its end and whether it closed. A one-line string
    /// ends at its line break when unterminated; a triple-quoted one runs
    /// to the end of input.
    fn string(&mut self, q: usize, raw: bool, depth: usize) -> (usize, bool) {
        let b = self.b;
        let quote = b[q];
        let triple = b.get(q + 1) == Some(&quote) && b.get(q + 2) == Some(&quote);
        let mut j = if triple { q + 3 } else { q + 1 };
        while j < b.len() {
            match b[j] {
                c if c == quote && !triple => return (j + 1, true),
                c if c == quote && b.get(j + 1) == Some(&quote) && b.get(j + 2) == Some(&quote) => {
                    return (j + 3, true);
                }
                b'\n' if !triple => return (j, false),
                b'\\' if !raw => {
                    if b.get(j + 1) == Some(&b'\n') && !triple {
                        return (j + 1, false);
                    }
                    j += 2;
                }
                b'$' if !raw && !self.off && b.get(j + 1) == Some(&b'{') => {
                    match self.interpolation(j + 2, depth) {
                        Some(end) => j = end,
                        None => {
                            // Never closes: `${` is text from here on.
                            self.off = true;
                            self.error = true;
                            j += 2;
                        }
                    }
                }
                _ => j += 1,
            }
        }
        (b.len(), false)
    }

    /// End (after the `}`) of the interpolation whose code starts at `j`,
    /// or `None` if it does not close (or is nested too deep).
    fn interpolation(&mut self, mut j: usize, depth: usize) -> Option<usize> {
        if depth >= MAX_INTERPOLATION_DEPTH {
            return None;
        }
        let b = self.b;
        let mut braces = 1usize;
        while j < b.len() {
            match self.special(j, depth + 1) {
                Ok((end, _, ok)) => {
                    if !ok {
                        return None;
                    }
                    j = end;
                    continue;
                }
                Err(skip) => {
                    match b[j] {
                        b'{' => braces += 1,
                        b'}' => {
                            braces -= 1;
                            if braces == 0 {
                                return Some(j + 1);
                            }
                        }
                        _ => {}
                    }
                    j += skip;
                }
            }
        }
        None
    }
}
