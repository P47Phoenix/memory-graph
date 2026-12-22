//! PowerShell lexing: the shared tokenizer between the forms it cannot
//! lex, which are found here first and emitted as one token each:
//!
//! - single-quoted strings `'...'` (`''` is a quote; they span lines): one
//!   Literal;
//! - double-quoted strings `"..."` (backtick escapes, `""` is a quote),
//!   whole even when a subexpression `$(...)` inside holds quotes,
//!   parentheses, other strings, here-strings or comments (its code is
//!   lexed as code is, then dropped): one Literal;
//! - here-strings `@'` ... `'@` and `@"` ... `"@` (the opener ends its
//!   line, the closer starts one; nothing inside is special): one Literal;
//! - comments `# ...` (where a word can start) and `<# ... #>`: one Comment
//!   each;
//! - braced variables `${any name}` (on one line, at most [`MAX_BRACED`]
//!   bytes) and the nameless variables `$_`, `$$`, `$?`, `$^`, `$1`: one
//!   Identifier;
//! - a backtick (the escape character, and the line continuation before a
//!   line break): one Punctuation, and so is a quote or backtick it
//!   escapes;
//! - the rest of a line after the stop-parsing token `--%`: one Literal.
//!
//! PowerShell reads the typographic quotes U+2018..U+201B as `'` and
//! U+201C..U+201E as `"`, and so does this lexer.
//!
//! Everything else is left to the shared tokenizer, as the fallback
//! tokenizer has it: a named variable `$name`, `$script:name` or `@splat`
//! is its sigil (`$` Punctuation, `@` Operator) followed by Identifier
//! tokens, so a search for `name` finds it, and a command name `Get-Item`
//! is `Get`, `-`, `Item`.
//!
//! Errors: only a here-string without its closing line, which cannot be a
//! misreading. Every other form that does not close backs off: an unclosed
//! quote is one Punctuation (and that kind of quote opens no more strings,
//! since none can close), an unclosed `<#` is plain tokens, an unclosed
//! `${` a plain `$`. A subexpression that does not close (or is nested more
//! than [`MAX_SUBEXPR_DEPTH`] deep) is text, as is every `$(` in a string
//! after it. Lexing is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::POWERSHELL_TOKENIZER;

/// Deepest string-in-subexpression nesting lexed as one literal.
pub const MAX_SUBEXPR_DEPTH: usize = 32;

/// Bytes a braced variable name `${...}` may take.
pub const MAX_BRACED: usize = 256;

/// PowerShell tokens, and whether a here-string was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        regions: Vec::new(),
        error: false,
        depth: 0,
        off_until: 0,
        dead_single: false,
        dead_double: false,
        dead_block: false,
        no_braced_until: 0,
    };
    lx.run();
    (assemble(src, &lx.regions), lx.error)
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    regions: Vec<(usize, usize, TokenClass)>,
    error: bool,
    /// Subexpression nesting of the code being lexed (0 at top level).
    depth: usize,
    /// No subexpression is looked for before this offset (one failed to
    /// close: it ran to the end of the input).
    off_until: usize,
    /// A `'` (`"`) failed to close: it opens no more strings.
    dead_single: bool,
    dead_double: bool,
    /// A `<#` found no `#>`: none later can either.
    dead_block: bool,
    /// No `${` is tried before this offset (one failed up to there).
    no_braced_until: usize,
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// The end of the line holding `i`: its `\n` or `\r`, or the input end.
fn line_end(b: &[u8], i: usize) -> usize {
    b.get(i..)
        .and_then(|s| s.iter().position(|&c| c == b'\n' || c == b'\r'))
        .map_or(b.len(), |p| i + p)
}

/// `end` moved back over trailing whitespace (of any kind), not before
/// `start`.
fn trim_end(src: &str, start: usize, end: usize) -> usize {
    src.get(start..end)
        .map_or(end, |s| start + s.trim_end().len())
}

impl Lexer<'_> {
    /// The quote character at `i`: whether it is a double quote, and its
    /// byte length (`'`, `"` and the typographic quotes PowerShell reads
    /// as them).
    fn quote(&self, i: usize) -> Option<(bool, usize)> {
        match *self.b.get(i)? {
            b'\'' => Some((false, 1)),
            b'"' => Some((true, 1)),
            0xE2 if self.b.get(i + 1) == Some(&0x80) => match *self.b.get(i + 2)? {
                0x98..=0x9B => Some((false, 3)),
                0x9C..=0x9E => Some((true, 3)),
                _ => None,
            },
            _ => None,
        }
    }

    fn push(&mut self, a: usize, b: usize, class: TokenClass) {
        if a < b {
            self.regions.push((a, b, class));
        }
    }

    fn run(&mut self) {
        let n = self.b.len();
        let mut i = 0;
        while i < n {
            i = self.step(i);
        }
    }

    /// One lexeme (or one byte of plain code) at `i`; returns where the
    /// next one starts.
    fn step(&mut self, i: usize) -> usize {
        let b = self.b;
        let Some(&c) = b.get(i) else {
            return i + 1;
        };
        match c {
            b'#' if self.comment_start(i) => {
                let end = trim_end(self.src, i + 1, line_end(b, i));
                self.push(i, end, TokenClass::Comment);
                end
            }
            b'<' if b.get(i + 1) == Some(&b'#') && !self.dead_block => {
                let close = b
                    .get(i + 2..)
                    .and_then(|s| s.windows(2).position(|w| w == b"#>"));
                match close {
                    Some(p) => {
                        let end = i + 2 + p + 2;
                        self.push(i, end, TokenClass::Comment);
                        end
                    }
                    None => {
                        self.dead_block = true;
                        i + 1
                    }
                }
            }
            b'\'' | b'"' | 0xE2 => match self.quote(i) {
                Some((double, len)) => self.string(i, double, len),
                None => i + 1,
            },
            b'@' if self.quote(i + 1).is_some() => self.here_string(i),
            b'`' => {
                self.push(i, i + 1, TokenClass::Punctuation);
                // An escaped quote or backtick opens and escapes nothing.
                let len = match self.quote(i + 1) {
                    Some((_, len)) => len,
                    None => usize::from(b.get(i + 1) == Some(&b'`')),
                };
                self.push(i + 1, i + 1 + len, TokenClass::Punctuation);
                i + 1 + len
            }
            b'$' => self.variable(i),
            b'-' if b.get(i..i + 3) == Some(b"--%") => self.stop_parsing(i),
            _ => i + 1,
        }
    }

    /// Whether the `#` at `i` starts a comment: it does where a word can
    /// start, not inside one (`a#b`, `C:\x\#1`, `` `# ``).
    fn comment_start(&self, i: usize) -> bool {
        let Some(&p) = i.checked_sub(1).and_then(|k| self.b.get(k)) else {
            return true;
        };
        if p < 0x80 {
            return !(p.is_ascii_alphanumeric() || b"_`\\/.:-*?~+%^!@$".contains(&p));
        }
        self.src
            .get(..i)
            .and_then(|s| s.chars().next_back())
            .is_some_and(|c| c.is_whitespace() || c == '\u{feff}')
    }

    /// The rest of the line after a stop-parsing token `--%` at `i` (a
    /// word of its own) is one literal.
    fn stop_parsing(&mut self, i: usize) -> usize {
        let b = self.b;
        let before = i
            .checked_sub(1)
            .and_then(|k| b.get(k))
            .is_none_or(u8::is_ascii_whitespace);
        if !before || !matches!(b.get(i + 3), Some(b' ' | b'\t')) {
            return i + 1;
        }
        let eol = line_end(b, i);
        let rest = self.src.get(i + 3..eol).unwrap_or_default();
        let a = eol - rest.trim_start().len();
        self.push(a, trim_end(self.src, a, eol), TokenClass::Literal);
        eol
    }

    /// A string whose opening quote (of `len` bytes) is at `i`.
    fn string(&mut self, i: usize, double: bool, len: usize) -> usize {
        let dead = if double {
            self.dead_double
        } else {
            self.dead_single
        };
        if !dead {
            let end = if double {
                self.double_body(i + len)
            } else {
                self.single_body(i + len)
            };
            if let Some(end) = end {
                self.push(i, end, TokenClass::Literal);
                return end;
            }
            // No later quote of this kind can close: it opens nothing more.
            if double {
                self.dead_double = true;
            } else {
                self.dead_single = true;
            }
        }
        self.push(i, i + len, TokenClass::Punctuation);
        i + len
    }

    /// The end (after the closing quote) of a single-quoted body from `j`.
    fn single_body(&self, mut j: usize) -> Option<usize> {
        let n = self.b.len();
        while j < n {
            match self.quote(j) {
                Some((false, len)) => match self.quote(j + len) {
                    // `''` is a quote character.
                    Some((false, l2)) => j += len + l2,
                    _ => return Some(j + len),
                },
                _ => j += 1,
            }
        }
        None
    }

    /// The end (after the closing quote) of a double-quoted body from `j`.
    fn double_body(&mut self, mut j: usize) -> Option<usize> {
        let b = self.b;
        let n = b.len();
        while j < n {
            match b.get(j) {
                Some(b'`') => j += 2,
                Some(b'$') if b.get(j + 1) == Some(&b'(') && j >= self.off_until => {
                    match self.subexpression(j + 2) {
                        Some(e) => j = e,
                        None => {
                            // Not closed: `$(` is text from here on.
                            self.off_until = n;
                            j += 2;
                        }
                    }
                }
                _ => match self.quote(j) {
                    Some((true, len)) => match self.quote(j + len) {
                        // `""` is a quote character.
                        Some((true, l2)) => j += len + l2,
                        _ => return Some(j + len),
                    },
                    _ => j += 1,
                },
            }
        }
        None
    }

    /// End (after the `)`) of the subexpression whose code starts at `j`,
    /// or `None` if it does not close (or is nested too deep). Its code is
    /// lexed as code is at top level, and what it emits is dropped: the
    /// string holding it is one token.
    fn subexpression(&mut self, mut j: usize) -> Option<usize> {
        if self.depth >= MAX_SUBEXPR_DEPTH {
            return None;
        }
        let regions = self.regions.len();
        let error = self.error;
        let dead = (self.dead_single, self.dead_double, self.dead_block);
        self.depth += 1;
        let n = self.b.len();
        let mut parens = 0usize;
        let mut end = None;
        while j < n {
            match self.b.get(j) {
                Some(b'(') => {
                    parens += 1;
                    j += 1;
                }
                Some(b')') if parens == 0 => {
                    end = Some(j + 1);
                    break;
                }
                Some(b')') => {
                    parens -= 1;
                    j += 1;
                }
                _ => j = self.step(j),
            }
        }
        self.depth -= 1;
        self.regions.truncate(regions);
        self.error = error;
        if end.is_none() {
            // What the attempt found unclosed was found from inside a
            // string: it says nothing about the code after that string.
            (self.dead_single, self.dead_double, self.dead_block) = dead;
        }
        end
    }

    /// A here-string whose `@` is at `i` (a quote follows), else `@`.
    fn here_string(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        let Some((double, len)) = self.quote(i + 1) else {
            return i + 1;
        };
        let mut k = i + 1 + len;
        while matches!(b.get(k), Some(b' ' | b'\t')) {
            k += 1;
        }
        // The opener ends its line.
        if !matches!(b.get(k), Some(b'\n' | b'\r')) {
            return i + 1;
        }
        // The closer starts a line.
        let mut p = k;
        while p < n {
            if matches!(b.get(p), Some(b'\n' | b'\r')) {
                if let Some((d, l2)) = self.quote(p + 1) {
                    if d == double && b.get(p + 1 + l2) == Some(&b'@') {
                        let end = p + 1 + l2 + 1;
                        self.push(i, end, TokenClass::Literal);
                        return end;
                    }
                }
            }
            p += 1;
        }
        self.error = true;
        self.push(i, trim_end(self.src, i + 1 + len, n), TokenClass::Literal);
        n
    }

    /// `${any name}`, `$_`, `$$`, `$?`, `$^`, `$1`: one token. A named
    /// variable is left to the shared tokenizer (`$`, then its name).
    fn variable(&mut self, i: usize) -> usize {
        let b = self.b;
        match b.get(i + 1) {
            Some(b'{') if i >= self.no_braced_until => {
                let stop = (i + 2 + MAX_BRACED).min(b.len());
                let mut j = i + 2;
                while j < stop {
                    match b.get(j) {
                        Some(b'\n' | b'\r') => break,
                        Some(b'`') => j += 2,
                        Some(b'}') if j > i + 2 => {
                            self.push(i, j + 1, TokenClass::Identifier);
                            return j + 1;
                        }
                        Some(b'}') => break,
                        _ => j += 1,
                    }
                }
                self.no_braced_until = j.min(stop).max(i + 1);
                i + 1
            }
            Some(b'$' | b'?' | b'^') => {
                self.push(i, i + 2, TokenClass::Identifier);
                i + 2
            }
            Some(b'_') if !b.get(i + 2).is_some_and(|&c| is_word(c)) => {
                self.push(i, i + 2, TokenClass::Identifier);
                i + 2
            }
            Some(c) if c.is_ascii_digit() => {
                let mut j = i + 1;
                while b.get(j).is_some_and(u8::is_ascii_digit) {
                    j += 1;
                }
                self.push(i, j, TokenClass::Identifier);
                j
            }
            _ => i + 1,
        }
    }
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
        for c in self.src.get(self.i..to).unwrap_or_default().chars() {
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
            let gap = src.get(gap_start..a).unwrap_or_default();
            for mut t in tokenize_with(gap, POWERSHELL_TOKENIZER) {
                shift(&mut t.span, gap_start as u32, bl, bc);
                out.push(t);
            }
            pos.advance(a);
        }
        if a < b {
            let (sl, sc) = (pos.line, pos.col);
            pos.advance(b);
            out.push(TokenDecl {
                text: src.get(a..b).unwrap_or_default().to_string(),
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
