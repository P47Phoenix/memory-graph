//! Kotlin lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a string, `"..."` or raw `"""..."""` (with any `$` prefix of a
//!   multi-dollar string, `$$"""..."""`), whole even when a template
//!   `${...}` inside it holds quotes, braces or other strings
//!   (`"${if (a) "}" else "{"}"`): one Literal;
//! - a block comment, which nests (`/* a /* b */ c */`): one Comment, and
//!   a line comment `//`: one Comment;
//! - a char literal `'x'`, `'\n'`, `'\u0041'`, `'"'`: one Literal;
//! - a backticked name `` `is empty` ``: one Identifier.
//!
//! Lexing is linear: templates nested more than [`MAX_TEMPLATE_DEPTH`]
//! deep fail, and once one template fails to close, later `${` are text.
//! Any unterminated form is a lexical error.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::KOTLIN_TOKENIZER;

/// Deepest string-in-template nesting lexed as one literal.
pub const MAX_TEMPLATE_DEPTH: usize = 32;

/// Kotlin tokens and whether a form was left unterminated.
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
            for mut t in tokenize_with(&src[gap_start..a], KOTLIN_TOKENIZER) {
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
    /// Templates are no longer looked for (one failed to close).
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

/// How far to move past a byte that starts no form: a whole run of `$`,
/// so a long run is not recounted from every position.
fn step(b: &[u8], i: usize) -> usize {
    if b[i] == b'$' {
        b[i..].iter().take_while(|&&c| c == b'$').count()
    } else {
        1
    }
}

/// Byte length of the UTF-8 character whose first byte is `c`.
fn char_len(c: u8) -> usize {
    match c {
        0xF0.. => 4,
        0xE0.. => 3,
        0xC0.. => 2,
        _ => 1,
    }
}

/// A char literal at `b[i] == '\''`: its end, if well formed.
fn char_literal(b: &[u8], i: usize) -> Option<usize> {
    let j = match *b.get(i + 1)? {
        b'\\' if b.get(i + 2) == Some(&b'u') => i + 7,
        b'\\' => i + 2 + char_len(*b.get(i + 2)?),
        b'\'' | b'\n' | b'\r' => return None,
        c => i + 1 + char_len(c),
    };
    (b.get(j) == Some(&b'\'')).then_some(j + 1)
}

impl Lexer<'_> {
    /// The form starting at `i`, if any: its end, token class and whether
    /// it was well formed. `depth` is the template nesting.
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
                let (end, ok) = self.string(i, 1, depth);
                (end, TokenClass::Literal, ok)
            }
            b'$' => {
                // A multi-dollar string `$$"..."`: the dollars open it.
                let run = b[i..].iter().take_while(|&&c| c == b'$').count();
                if b.get(i + run) != Some(&b'"') {
                    return None;
                }
                let (end, ok) = self.string(i + run, run, depth);
                (end, TokenClass::Literal, ok)
            }
            b'\'' => match char_literal(b, i) {
                Some(end) => (end, TokenClass::Literal, true),
                None => (i + 1, TokenClass::Punctuation, false),
            },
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

    /// The string whose opening quote is at `q`, interpolating with
    /// `dollars` `$` before a `{`: its end and whether it closed. A plain
    /// string ends at its line break when unterminated; a raw one runs to
    /// the end of input.
    fn string(&mut self, q: usize, dollars: usize, depth: usize) -> (usize, bool) {
        let b = self.b;
        let raw = b[q..].starts_with(b"\"\"\"");
        let mut j = if raw { q + 3 } else { q + 1 };
        while j < b.len() {
            match b[j] {
                b'"' if raw && b[j..].starts_with(b"\"\"\"") => {
                    // Extra quotes before the closing three are content.
                    let run = b[j..].iter().take_while(|&&c| c == b'"').count();
                    return (j + run, true);
                }
                b'"' if !raw => return (j + 1, true),
                b'\n' if !raw => return (j, false),
                b'\\' if !raw => {
                    if b.get(j + 1) == Some(&b'\n') {
                        return (j + 1, false);
                    }
                    j += 2;
                }
                b'$' => {
                    let run = b[j..].iter().take_while(|&&c| c == b'$').count();
                    j += run;
                    if run >= dollars && !self.off && b.get(j) == Some(&b'{') {
                        match self.template(j + 1, depth) {
                            Some(end) => j = end,
                            None => {
                                // Never closes: the `${` is text from here on.
                                self.off = true;
                                self.error = true;
                                j += 1;
                            }
                        }
                    }
                }
                _ => j += 1,
            }
        }
        (b.len(), false)
    }

    /// End (after the `}`) of the template whose code starts at `j`, or
    /// `None` if it does not close (or is nested too deep).
    fn template(&mut self, mut j: usize, depth: usize) -> Option<usize> {
        if depth >= MAX_TEMPLATE_DEPTH {
            return None;
        }
        let b = self.b;
        let mut braces = 1usize;
        while j < b.len() {
            if let Some((end, _, ok)) = self.special(j, depth + 1) {
                if !ok {
                    return None;
                }
                j = end;
                continue;
            }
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
            j += step(b, j);
        }
        None
    }
}
