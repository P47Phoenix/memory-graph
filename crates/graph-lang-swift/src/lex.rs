//! Swift lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a string, `"..."` or multi-line `"""..."""`, with any extended
//!   delimiter (`#"..."#`, `##"""..."""##`), whole even when an
//!   interpolation `\(...)` (`\#(...)` in `#"..."#`) inside it holds quotes,
//!   parentheses or other strings: one Literal;
//! - an extended regex literal `#/.../#`: one Literal;
//! - a block comment, which nests (`/* a /* b */ c */`): one Comment, and
//!   a line comment `//`: one Comment;
//! - a backticked name `` `default` ``: one Identifier, and so is an
//!   identifier holding `$` (`$0`, `$binding`, `_$x`), which the shared
//!   tokenizer would split at the `$`.
//!
//! Lexing is linear: interpolations nested more than
//! [`MAX_INTERPOLATION_DEPTH`] deep fail, once one interpolation fails to
//! close later `\(` are text, and once one `#/` finds no closing `/#` later
//! ones are not looked for. An unterminated string, interpolation, comment
//! or backticked name is a lexical error. A bare regex literal (`/a+/`) is
//! not recognized: it is lexed as code.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::SWIFT_TOKENIZER;

/// Deepest string-in-interpolation nesting lexed as one literal.
pub const MAX_INTERPOLATION_DEPTH: usize = 32;

/// Swift tokens and whether a form was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let mut lx = Lexer {
        b: src.as_bytes(),
        off: false,
        regex_off: false,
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
            None => i += step(lx.b, i),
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
            for mut t in tokenize_with(&src[gap_start..a], SWIFT_TOKENIZER) {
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
    /// `#/.../#` regex literals are no longer looked for (one did not close).
    regex_off: bool,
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

/// A byte that can be part of an identifier (or of a non-ASCII character,
/// which the shared tokenizer handles).
fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// Whether `b[j..]` starts with `n` `#`.
fn hashes(b: &[u8], j: usize, n: usize) -> bool {
    b.get(j..j + n)
        .is_some_and(|h| h.iter().all(|&c| c == b'#'))
}

impl Lexer<'_> {
    /// The form starting at `i`, if any: its end, token class and whether
    /// it was well formed. `depth` is the interpolation nesting.
    fn special(&mut self, i: usize, depth: usize) -> Option<(usize, TokenClass, bool)> {
        let b = self.b;
        let next = b.get(i + 1).copied();
        Some(match b[i] {
            b'/' if next == Some(b'/') => (line_end(b, i), TokenClass::Comment, true),
            b'/' if next == Some(b'*') => {
                let (end, ok) = nested_comment(b, i);
                (end, TokenClass::Comment, ok)
            }
            b'"' => {
                let (end, ok) = self.string(i, 0, depth);
                (end, TokenClass::Literal, ok)
            }
            b'#' => {
                let n = b[i..].iter().take_while(|&&c| c == b'#').count();
                match b.get(i + n) {
                    Some(b'"') => {
                        let (end, ok) = self.string(i + n, n, depth);
                        (end, TokenClass::Literal, ok)
                    }
                    Some(b'/') if !self.regex_off => match self.regex(i + n + 1, n) {
                        Some(end) => (end, TokenClass::Literal, true),
                        None => {
                            self.regex_off = true;
                            return None;
                        }
                    },
                    _ => return None,
                }
            }
            c if (c.is_ascii_alphabetic() || c == b'_' || c == b'$')
                && !(i > 0 && ident_byte(b[i - 1])) =>
            {
                // An identifier holding `$` (`$0`, `$binding`, `_$x`) is one
                // token (the shared tokenizer would split it at the `$`).
                let n = b[i..].iter().take_while(|&&c| ident_byte(c)).count();
                let run = &b[i..i + n];
                if !run.contains(&b'$') || run.iter().any(|&c| c >= 0x80) {
                    return None;
                }
                (i + n, TokenClass::Identifier, true)
            }
            b'`' => match b[i + 1..]
                .iter()
                .position(|&c| matches!(c, b'`' | b'\n' | b'\r'))
            {
                Some(p) if b[i + 1 + p] == b'`' && p > 0 => {
                    (i + p + 2, TokenClass::Identifier, true)
                }
                _ => (i + 1, TokenClass::Punctuation, false),
            },
            _ => return None,
        })
    }

    /// End of an extended regex literal `#/.../#` with `n` hashes whose
    /// body starts at `j`: on one line, or (when the opener ends its line)
    /// up to a closing line.
    fn regex(&self, j: usize, n: usize) -> Option<usize> {
        let b = self.b;
        let multi = matches!(b.get(j), Some(b'\n' | b'\r'));
        let mut k = j;
        while k < b.len() {
            match b[k] {
                b'\n' if !multi => return None,
                b'\\' => k += 2,
                b'/' if hashes(b, k + 1, n) => return Some(k + 1 + n),
                _ => k += 1,
            }
        }
        None
    }

    /// The string whose opening quote is at `q`, delimited by `n` `#` on
    /// each side (`#"..."#`): its end and whether it closed. A one-line
    /// string ends at its line break when unterminated; a multi-line one
    /// runs to the end of input.
    fn string(&mut self, q: usize, n: usize, depth: usize) -> (usize, bool) {
        let b = self.b;
        // `"""` opens a multi-line string only when the rest of its line is
        // blank; otherwise (`#""""#`, `#"""a"#`) it is a one-line string
        // whose content starts with quotes.
        let multi = b[q..].starts_with(b"\"\"\"")
            && b[q + 3..]
                .iter()
                .take_while(|&&c| c != b'\n')
                .all(|&c| matches!(c, b' ' | b'\t' | b'\r'));
        let mut j = if multi { q + 3 } else { q + 1 };
        while j < b.len() {
            match b[j] {
                b'"' if multi && b[j..].starts_with(b"\"\"\"") && hashes(b, j + 3, n) => {
                    return (j + 3 + n, true);
                }
                b'"' if !multi && hashes(b, j + 1, n) => return (j + 1 + n, true),
                b'\n' if !multi => return (j, false),
                b'\\' if hashes(b, j + 1, n) => {
                    let k = j + 1 + n;
                    match b.get(k) {
                        Some(b'(') if !self.off => match self.interpolation(k + 1, depth) {
                            Some(end) => j = end,
                            None => {
                                // Never closes: `\(` is text from here on.
                                self.off = true;
                                self.error = true;
                                j = k + 1;
                            }
                        },
                        Some(b'\n') if !multi => return (k, false),
                        _ => j = k + 1,
                    }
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
            j += step(b, j);
        }
        None
    }
}

/// How far to move past a byte that starts no form: a whole run of `#`,
/// so a long run is not recounted from every position.
fn step(b: &[u8], i: usize) -> usize {
    if b[i] == b'#' {
        b[i..].iter().take_while(|&&c| c == b'#').count()
    } else {
        1
    }
}
