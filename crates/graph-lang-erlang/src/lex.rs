//! Erlang lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - a comment, `%` to the end of its line, and the `#!` line of an escript:
//!   one Comment;
//! - a string `"..."` (it may span lines), a triple-quoted string (OTP 27)
//!   and a sigil `~b"..."`: one Literal;
//! - a character `$a`, `$\n`, `$\x{41}`, `$"`, `$ `: one Literal;
//! - a quoted atom `'a b'`: one Identifier; if it holds a plain word
//!   (`'end'`), its quotes are tokens of their own, so the bare word is found;
//! - a word holding an `@`: one Identifier;
//! - a number, which ends before a `.` that no digit follows, and holds its
//!   base and its exponent's sign (`16#ff`, `1.5e-3`): one Literal.
//!
//! `"""` opens a triple-quoted string only if nothing follows it on its line
//! and a line that starts with as many quotes comes later; else it is, as
//! before OTP 27, an empty string and the start of another.
//!
//! A string, quoted atom or sigil that never closes takes the rest of the
//! input and is a lexical error, so lexing is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::ERLANG_TOKENIZER;

/// Erlang tokens and whether a form was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        closers: None,
        run: (0, false),
    };
    let b = lx.b;
    let mut regions = Vec::new();
    let mut error = false;
    let mut i = 0;
    while i < b.len() {
        match lx.special(i) {
            Some((end, TokenClass::Identifier, true)) if plain_word(&src[i..end]) => {
                regions.push((i, i + 1, TokenClass::Punctuation));
                regions.push((i + 1, end - 1, TokenClass::Identifier));
                regions.push((end - 1, end, TokenClass::Punctuation));
                i = end;
            }
            Some((end, class, ok)) => {
                error |= !ok;
                regions.push((i, end, class));
                i = end;
            }
            None => i = lx.word_end(i).max(i + 1),
        }
    }
    (assemble(src, &regions), error)
}

/// Whether `s` is a quoted atom holding a plain word.
fn plain_word(s: &str) -> bool {
    s.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .is_some_and(|w| {
            w.starts_with(|c: char| c.is_alphabetic() || c == '_') && w.chars().all(word_char)
        })
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    /// The lines that start with three quotes or more, built when first
    /// needed: the offset of the first quote, their number, and the largest
    /// number from there on.
    closers: Option<Vec<(usize, usize, usize)>>,
    /// The last run of quotes looked at: its end, and whether nothing but
    /// blanks follows it on its line.
    run: (usize, bool),
}

impl Lexer<'_> {
    /// End of the word at `i`; `i` if none starts there.
    fn word_end(&self, i: usize) -> usize {
        let Some(rest) = self.src.get(i..) else {
            return i;
        };
        i + rest.find(|c| !word_char(c)).unwrap_or(rest.len())
    }

    /// The form starting at `i`, if any: its end, token class and whether
    /// it was well formed.
    fn special(&mut self, i: usize) -> Option<(usize, TokenClass, bool)> {
        let b = self.b;
        Some(match b[i] {
            b'%' => (line_end(b, i), TokenClass::Comment, true),
            b'#' if b.get(i + 1) == Some(&b'!') && (i == 0 || &b[..i] == b"\xef\xbb\xbf") => {
                (line_end(b, i), TokenClass::Comment, true)
            }
            b'"' => {
                let (end, ok) = match self.triple(i) {
                    Some(end) => (end, true),
                    None => quoted(b, i, b'"', true),
                };
                (end, TokenClass::Literal, ok)
            }
            b'\'' => {
                let (end, ok) = quoted(b, i, b'\'', true);
                (end, TokenClass::Identifier, ok)
            }
            b'$' => (self.character(i)?, TokenClass::Literal, true),
            b'~' => {
                let (end, ok) = self.sigil(i)?;
                (end, TokenClass::Literal, ok)
            }
            // Not Erlang; the shared tokenizer would read a string to the next one.
            b'`' => (i + 1, TokenClass::Punctuation, true),
            c if c.is_ascii_digit() => (number(b, i), TokenClass::Literal, true),
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let end = self.word_end(i);
                if !b[i..end].contains(&b'@') {
                    return None;
                }
                (end, TokenClass::Identifier, true)
            }
            _ => return None,
        })
    }

    /// End of the character at `i` (`$a`, `$\n`, `$\^A`, `$\x{41}`, `$\101`).
    fn character(&self, i: usize) -> Option<usize> {
        let mut c = self.src[i + 1..].chars();
        let first = c.next().filter(|c| !matches!(c, '\n' | '\r'))?;
        let j = i + 1 + first.len_utf8();
        if first != '\\' {
            return Some(j);
        }
        let hex = |k: usize, n: usize| {
            let digits = self.b[k.min(self.b.len())..].iter().take(n);
            k + digits.take_while(|c| c.is_ascii_hexdigit()).count()
        };
        Some(match c.next() {
            None | Some('\n' | '\r') => j,
            Some('^') => j + 1 + c.next().filter(|c| c.is_ascii_graphic()).map_or(0, |_| 1),
            Some('x') if self.b.get(j + 1) == Some(&b'{') => {
                let end = hex(j + 2, 8);
                end + usize::from(self.b.get(end) == Some(&b'}'))
            }
            Some('x') => hex(j + 1, 2),
            Some('0'..='7') => {
                let digits = self.b[j..].iter().take(3);
                j + digits.take_while(|c| matches!(c, b'0'..=b'7')).count()
            }
            Some(e) => j + e.len_utf8(),
        })
    }

    /// End of the sigil at `i` and whether it closed, if one is there: `~`,
    /// a name, and a string or a text in brackets or between two delimiters.
    fn sigil(&mut self, i: usize) -> Option<(usize, bool)> {
        let b = self.b;
        let name = b[i + 1..].iter().take_while(|c| c.is_ascii_alphabetic());
        let j = i + 1 + name.count();
        let close = match *b.get(j)? {
            b'(' => b')',
            b'[' => b']',
            b'{' => b'}',
            b'<' => b'>',
            c @ (b'/' | b'|' | b'\'' | b'"' | b'`' | b'#') => c,
            _ => return None,
        };
        if let Some(end) = self.triple(j) {
            return Some((end, true));
        }
        // `~B` and `~S` have no escapes.
        Some(quoted(b, j, close, !b[i + 1].is_ascii_uppercase()))
    }

    /// End of the triple-quoted string at `i`, if one is there.
    fn triple(&mut self, i: usize) -> Option<usize> {
        let b = self.b;
        if i >= self.run.0 {
            let end = i + quotes(b, i);
            let next = b[end..].iter().find(|&&c| !blank(c));
            self.run = (end, next.is_none_or(|&c| c == b'\n'));
        }
        let n = self.run.0 - i;
        if n < 3 || !self.run.1 {
            return None;
        }
        let closers = self.closers.get_or_insert_with(|| closers(b));
        let mut k = closers.partition_point(|&(at, ..)| at <= i);
        if closers.get(k)?.2 < n {
            return None;
        }
        // The largest count from `k` on is enough, so this one ends; the
        // cursor goes past every line looked at.
        while closers[k].1 < n {
            k += 1;
        }
        Some(closers[k].0 + n)
    }
}

/// See [`Lexer::closers`].
fn closers(b: &[u8]) -> Vec<(usize, usize, usize)> {
    let mut v = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && blank(b[i]) {
            i += 1;
        }
        let n = quotes(b, i);
        if n >= 3 {
            v.push((i, n, n));
        }
        i = b[i..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(b.len(), |p| i + p + 1);
    }
    for k in (1..v.len()).rev() {
        v[k - 1].2 = v[k - 1].2.max(v[k].2);
    }
    v
}

/// The number of `"` at `i`.
fn quotes(b: &[u8], i: usize) -> usize {
    b[i..].iter().take_while(|&&c| c == b'"').count()
}

fn blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r')
}

/// End of the text whose opening delimiter is at `i`, and whether the `close`
/// after it was found (`\` escapes the next character, with `escapes`).
fn quoted(b: &[u8], i: usize, close: u8, escapes: bool) -> (usize, bool) {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' if escapes => j += 2,
            c if c == close => return (j + 1, true),
            _ => j += 1,
        }
    }
    (b.len(), false)
}

/// End of the number at `i`: a `.` belongs to it only before a digit (so
/// `0..9` and `X = 1.` end at the `.`), a sign only in an exponent.
fn number(b: &[u8], i: usize) -> usize {
    let at = |j: usize| b.get(j).copied().unwrap_or(0);
    let run = |mut j: usize, digit: fn(&u8) -> bool| {
        while digit(&at(j)) || (at(j) == b'_' && digit(&at(j + 1))) {
            j += 1;
        }
        j
    };
    let mut j = run(i, u8::is_ascii_digit);
    if at(j) == b'#' && at(j + 1).is_ascii_alphanumeric() {
        return run(j + 1, u8::is_ascii_alphanumeric);
    }
    if at(j) == b'.' && at(j + 1).is_ascii_digit() {
        j = run(j + 1, u8::is_ascii_digit);
        let sign = usize::from(matches!(at(j + 1), b'+' | b'-'));
        if matches!(at(j), b'e' | b'E') && at(j + 1 + sign).is_ascii_digit() {
            j = run(j + 1 + sign, u8::is_ascii_digit);
        }
    }
    j
}

/// A character of an atom or variable.
fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '@'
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
            for mut t in tokenize_with(&src[gap_start..a], ERLANG_TOKENIZER) {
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
