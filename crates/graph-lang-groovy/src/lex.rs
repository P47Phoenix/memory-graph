//! Groovy lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - strings `'...'` and GStrings `"..."` (one line; a `\` before the line
//!   break continues it), whole even when an interpolation `${...}` inside
//!   holds quotes, braces, other strings, slashy strings or comments (its
//!   code is lexed as code is, then dropped; it may run over lines):
//!   one Literal. `$name` in a GString is part of the literal;
//! - triple-quoted strings `'''...'''` and `"""..."""` (the latter with
//!   interpolations), over lines: one Literal;
//! - slashy strings `/.../` where an operand is expected (never past the
//!   end of their line) and dollar-slashy strings `$/.../$` (over lines):
//!   one Literal;
//! - comments `// ...`, `/* ... */` and a first-line `#!`: one Comment
//!   each.
//!
//! Whether `/` opens a slashy string depends on the previous lexeme, as in
//! Groovy's own lexer: it does at the start of a line and after an operator,
//! an opening bracket or a keyword such as `return`, `in` or `case`; after
//! a name, a number, a string, `this`, `null`, a closing bracket or `++`
//! it divides.
//!
//! Errors: only a triple-quoted string without its end, which cannot be a
//! misreading. Every other form that does not close backs off: an unclosed
//! quote is one Punctuation token (and no other quote of its kind opens a
//! string before the end of that line), an unclosed slashy or dollar-slashy
//! string or `/*` is plain operators, and an interpolation that does not
//! close within [`TEMPLATE_WINDOW`] bytes is text. Lexing is linear: each
//! back-off records the offset up to which the same guess is not made
//! again, and interpolations nested more than [`MAX_TEMPLATE_DEPTH`] deep
//! are text.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};

use crate::GROOVY_TOKENIZER;

/// Deepest string-in-interpolation nesting lexed as one literal.
pub const MAX_TEMPLATE_DEPTH: usize = 16;

/// Bytes an interpolation `${...}` may span.
pub const TEMPLATE_WINDOW: usize = 16 * 1024;

/// Words after which an operand is expected (so `/` opens a slashy
/// string): Groovy's keywords other than the value-like ones (`this`,
/// `super`, `null`, `true`, `false` and the primitive types).
const OPERAND_KEYWORDS: &[&[u8]] = &[
    b"abstract",
    b"as",
    b"assert",
    b"break",
    b"case",
    b"catch",
    b"class",
    b"const",
    b"continue",
    b"def",
    b"default",
    b"do",
    b"else",
    b"enum",
    b"extends",
    b"final",
    b"finally",
    b"for",
    b"goto",
    b"if",
    b"implements",
    b"import",
    b"in",
    b"instanceof",
    b"interface",
    b"native",
    b"new",
    b"package",
    b"private",
    b"protected",
    b"public",
    b"return",
    b"static",
    b"strictfp",
    b"switch",
    b"synchronized",
    b"throw",
    b"throws",
    b"trait",
    b"transient",
    b"try",
    b"var",
    b"volatile",
    b"while",
    b"yield",
];

/// Groovy tokens and whether a triple-quoted string was left unterminated.
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        regions: Vec::new(),
        error: false,
        operand: true,
        sign_at: usize::MAX,
        depth: 0,
        limit: src.len(),
        off_until: 0,
        cut: Cuts::default(),
        eol: (1, 0),
    };
    lx.run();
    (assemble(src, &lx.regions), lx.error)
}

/// Offsets before which a guess that failed is not made again.
#[derive(Clone, Copy, Default)]
struct Cuts {
    /// No slashy string opens before this offset.
    slashy: usize,
    /// No dollar-slashy string opens before this offset.
    dollar: usize,
    /// No `/*` comment opens before this offset.
    block: usize,
    /// No `"` string opens before this offset.
    dq: usize,
    /// No `'` string opens before this offset.
    sq: usize,
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    regions: Vec<(usize, usize, TokenClass)>,
    error: bool,
    /// An operand is expected (the last lexeme was an operator, an opening
    /// bracket, a keyword or a line break).
    operand: bool,
    /// Offset of the last `+` or `-` that was an operator (for `++`).
    sign_at: usize,
    /// Interpolation nesting of the code being lexed (0 at top level).
    depth: usize,
    /// Where the code being lexed ends (the input end at top level; inside
    /// an interpolation, the end of its window).
    limit: usize,
    /// No interpolation is looked for before this offset: the end of the
    /// window one failed to close in.
    off_until: usize,
    cut: Cuts,
    /// A line break (or the input's end) and an offset with none between
    /// them: the last answer of [`Lexer::line_end`], so that a line with
    /// many slashy strings is searched for its end once.
    eol: (usize, usize),
}

fn trim_end(b: &[u8], start: usize, mut end: usize) -> usize {
    while end > start && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

fn is_break(c: u8) -> bool {
    c == b'\n' || c == b'\r'
}

impl<'a> Lexer<'a> {
    /// The byte length of the word character at `i` (a letter, digit, `_`
    /// or `$`), or 0.
    fn wl(&self, i: usize) -> usize {
        match self.b.get(i) {
            Some(&c) if c < 0x80 => {
                usize::from(c.is_ascii_alphanumeric() || c == b'_' || c == b'$')
            }
            Some(_) => self
                .src
                .get(i..)
                .and_then(|s| s.chars().next())
                .filter(|c| c.is_alphanumeric())
                .map_or(0, char::len_utf8),
            None => 0,
        }
    }

    fn push(&mut self, a: usize, b: usize, class: TokenClass) {
        if a < b {
            self.regions.push((a, b, class));
        }
    }

    fn run(&mut self) {
        let b = self.b;
        let n = b.len();
        let mut i = if b.starts_with("\u{feff}".as_bytes()) {
            3
        } else {
            0
        };
        if b[i..].starts_with(b"#!") {
            let end = self.line_end(i);
            self.push(i, trim_end(b, i, end), TokenClass::Comment);
            i = end;
        }
        while i < n {
            i = self.step(i);
        }
    }

    /// The offset of the line break at or after `i <= limit` (or the
    /// limit).
    fn line_end(&mut self, i: usize) -> usize {
        let (from, end) = self.eol;
        if !(from <= i && i <= end) {
            let b = self.b;
            let end = b[i..]
                .iter()
                .position(|&c| is_break(c))
                .map_or(b.len(), |p| i + p);
            self.eol = (i, end);
        }
        self.eol.1.min(self.limit)
    }

    /// One lexeme (or space) at `i < limit`; returns where the next one
    /// starts (after `i`, at most `limit`).
    fn step(&mut self, i: usize) -> usize {
        let b = self.b;
        let c = b[i];
        match c {
            b'\n' | b'\r' => {
                self.operand = true;
                i + 1
            }
            b' ' | b'\t' | 0x0b | 0x0c => i + 1,
            b'/' => self.slash(i),
            b'\'' => self.quote(i, false),
            b'"' => self.quote(i, true),
            b'$' if b.get(i + 1) == Some(&b'/')
                && self.operand
                && i >= self.cut.dollar
                && i + 1 < self.limit =>
            {
                match self.dollar_slashy(i) {
                    Some(end) => {
                        self.push(i, end, TokenClass::Literal);
                        self.operand = false;
                        end
                    }
                    None => {
                        self.cut.dollar = self.limit;
                        self.word(i)
                    }
                }
            }
            b')' | b']' | b'}' => {
                self.operand = false;
                i + 1
            }
            b'+' | b'-' => {
                // `x++ / 2`: a postfix operator ends in a value.
                if i > 0 && b[i - 1] == c && self.sign_at == i - 1 {
                    self.operand = false;
                    self.sign_at = usize::MAX;
                } else {
                    self.operand = true;
                    self.sign_at = i;
                }
                i + 1
            }
            _ if c < 0x80 => {
                if self.wl(i) > 0 {
                    self.word(i)
                } else {
                    self.operand = true;
                    i + 1
                }
            }
            _ => {
                if self.wl(i) > 0 {
                    return self.word(i);
                }
                // Another character: whitespace leaves the state alone.
                let ch = self.src.get(i..).and_then(|s| s.chars().next());
                let len = ch.map_or(1, char::len_utf8);
                if !ch.is_some_and(char::is_whitespace) {
                    self.operand = true;
                }
                (i + len).min(self.limit).max(i + 1)
            }
        }
    }

    /// A name, keyword or number at `i`.
    fn word(&mut self, i: usize) -> usize {
        let b = self.b;
        let mut j = i;
        loop {
            let l = self.wl(j);
            if l == 0 || j + l > self.limit {
                break;
            }
            j += l;
        }
        // `1.5`, not `1..2` or `1.times`.
        if b[i].is_ascii_digit() {
            while j + 1 < self.limit && b[j] == b'.' && b[j + 1].is_ascii_digit() {
                j += 1;
                while j < self.limit && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
            }
        }
        let j = j.max(i + 1);
        // `$` is a letter in a Groovy name (and a name by itself, but
        // not before `{`: `${name}` in a template file); the shared
        // tokenizer would split the name at it.
        let template = j == i + 1 && b.get(j) == Some(&b'{');
        if !template && !b[i].is_ascii_digit() && b[i..j].contains(&b'$') {
            self.push(i, j, TokenClass::Identifier);
        }
        self.operand = OPERAND_KEYWORDS.contains(&&b[i..j]);
        j
    }

    /// `//`, `/*`, a slashy string or the operator `/` at `i`.
    fn slash(&mut self, i: usize) -> usize {
        let b = self.b;
        let lim = self.limit;
        if i + 1 < lim && b[i + 1] == b'/' {
            let end = self.line_end(i);
            self.push(i, trim_end(b, i, end), TokenClass::Comment);
            return end;
        }
        if i + 1 < lim && b[i + 1] == b'*' && i >= self.cut.block {
            let mut j = i + 2;
            while j + 1 < lim {
                if b[j] == b'*' && b[j + 1] == b'/' {
                    self.push(i, j + 2, TokenClass::Comment);
                    return j + 2;
                }
                j += 1;
            }
            // No `*/` from here on: no later `/*` closes either.
            self.cut.block = lim;
        }
        if self.operand && i >= self.cut.slashy {
            match self.slashy(i) {
                Ok(end) => {
                    self.push(i, end, TokenClass::Literal);
                    self.operand = false;
                    return end;
                }
                Err(scanned) => self.cut.slashy = scanned,
            }
        }
        self.operand = true;
        i + 1
    }

    /// The end of the slashy string opening at `i`, or where the scan gave
    /// up (the end of the line).
    fn slashy(&mut self, i: usize) -> Result<usize, usize> {
        let b = self.b;
        let lim = self.limit;
        let mut j = i + 1;
        while j < lim {
            match b[j] {
                b'/' => return Ok(j + 1),
                b'\n' | b'\r' => return Err(j),
                b'\\' if j + 1 < lim && !is_break(b[j + 1]) => j += 2,
                b'$' if j + 1 < lim && b[j + 1] == b'{' && j >= self.off_until => {
                    // On its line only.
                    let line = self.line_end(j);
                    match self.template(j + 2, line) {
                        Some(e) => j = e,
                        None => j += 2,
                    }
                }
                _ => j += 1,
            }
        }
        Err(lim)
    }

    /// The end of the dollar-slashy string opening at `i` (`$/`), if it
    /// closes.
    fn dollar_slashy(&mut self, i: usize) -> Option<usize> {
        let b = self.b;
        let lim = self.limit;
        let mut j = i + 2;
        while j < lim {
            match b[j] {
                b'/' if j + 1 < lim && b[j + 1] == b'$' => return Some(j + 2),
                b'$' if j + 1 < lim && b[j + 1] == b'{' && j >= self.off_until => {
                    match self.template(j + 2, lim) {
                        Some(e) => j = e,
                        None => j += 2,
                    }
                }
                b'$' if j + 1 < lim && (b[j + 1] == b'$' || b[j + 1] == b'/') => j += 2,
                _ => j += 1,
            }
        }
        None
    }

    /// A string opening with the quote at `i` (`gstring`: `"`).
    fn quote(&mut self, i: usize, gstring: bool) -> usize {
        let b = self.b;
        let lim = self.limit;
        let q = b[i];
        if i + 2 < lim && b[i + 1] == q && b[i + 2] == q {
            let (end, ok) = self.triple(i + 3, q, gstring);
            self.error |= !ok;
            self.push(i, end, TokenClass::Literal);
            self.operand = false;
            return end;
        }
        let dead = if gstring { self.cut.dq } else { self.cut.sq };
        if i >= dead {
            match self.one_line(i + 1, q, gstring) {
                Ok(end) => {
                    self.push(i, end, TokenClass::Literal);
                    self.operand = false;
                    return end;
                }
                Err(scanned) => {
                    if gstring {
                        self.cut.dq = scanned;
                    } else {
                        self.cut.sq = scanned;
                    }
                }
            }
        }
        // Not closed on its line: the quote alone.
        self.push(i, i + 1, TokenClass::Punctuation);
        self.operand = true;
        i + 1
    }

    /// The end of a one-line string whose body starts at `j`, or where the
    /// scan gave up (its line's end).
    fn one_line(&mut self, mut j: usize, q: u8, gstring: bool) -> Result<usize, usize> {
        let b = self.b;
        let lim = self.limit;
        while j < lim {
            let c = b[j];
            if c == q {
                return Ok(j + 1);
            }
            match c {
                b'\n' | b'\r' => return Err(j),
                b'\\' => {
                    // An escape; `\` before a line break continues the
                    // string on the next line.
                    j += if b[j + 1..lim].starts_with(b"\r\n") {
                        3
                    } else {
                        2
                    };
                }
                b'$' if gstring && j + 1 < lim && b[j + 1] == b'{' && j >= self.off_until => {
                    match self.template(j + 2, lim) {
                        Some(e) => j = e,
                        None => j += 2,
                    }
                }
                _ => j += 1,
            }
        }
        Err(lim)
    }

    /// The end of a triple-quoted string whose body starts at `j`, and
    /// whether it closed (unterminated, it ends at the limit).
    fn triple(&mut self, mut j: usize, q: u8, gstring: bool) -> (usize, bool) {
        let b = self.b;
        let lim = self.limit;
        while j < lim {
            let c = b[j];
            if c == q && b[j..lim].starts_with(&[q, q, q]) {
                return (j + 3, true);
            }
            match c {
                b'\\' => j += 2,
                b'$' if gstring && j + 1 < lim && b[j + 1] == b'{' && j >= self.off_until => {
                    match self.template(j + 2, lim) {
                        Some(e) => j = e,
                        None => j += 2,
                    }
                }
                _ => j += 1,
            }
        }
        (lim, false)
    }

    /// End (after the `}`) of the interpolation whose code starts at `j`,
    /// or `None` if it does not close before `limit` or within
    /// [`TEMPLATE_WINDOW`] bytes (or is nested too deep); then no
    /// interpolation is looked for before the end of that window. Its code
    /// is lexed as code is at top level (strings, slashy strings, comments,
    /// nested interpolations), and what it emits is dropped: the literal
    /// holding it is one token.
    fn template(&mut self, mut j: usize, limit: usize) -> Option<usize> {
        let limit = limit.min(j.saturating_add(TEMPLATE_WINDOW));
        if self.depth >= MAX_TEMPLATE_DEPTH {
            self.off_until = self.off_until.max(limit);
            return None;
        }
        let saved = (
            self.operand,
            self.sign_at,
            self.regions.len(),
            self.error,
            self.cut,
            self.limit,
        );
        self.depth += 1;
        self.limit = limit;
        self.operand = true;
        let b = self.b;
        let mut braces = 0usize;
        let mut end = None;
        while j < limit {
            match b[j] {
                b'{' => {
                    braces += 1;
                    self.operand = true;
                    j += 1;
                }
                b'}' if braces == 0 => {
                    end = Some(j + 1);
                    break;
                }
                b'}' => {
                    braces -= 1;
                    self.operand = false;
                    j += 1;
                }
                _ => j = self.step(j),
            }
        }
        self.depth -= 1;
        let (operand, sign_at, regions, error, cut, outer_limit) = saved;
        self.operand = operand;
        self.sign_at = sign_at;
        self.error = error;
        self.limit = outer_limit;
        self.regions.truncate(regions);
        if end.is_none() {
            // The bytes scanned are read again as text and code: forget
            // what the attempt learnt about them within its window. (A
            // closed interpolation keeps its cut-offs, so a run of them
            // does not repeat a scan that failed.)
            self.cut = cut;
            self.off_until = self.off_until.max(limit);
        }
        // Known limit of keeping them: a cut-off learnt inside a closed
        // interpolation ends at that interpolation's window, not at the
        // input's end (`cut.block = lim` when a `/*` did not close before
        // the window's end), and it stays in force for the code after the
        // `}`. A real `/* ... */` (or string) that opens after the
        // interpolation but before its 16 KiB window would have ended is
        // then read as operators and words, not as one token. It takes an
        // unclosed `/*` or quote inside a `${...}` that still closes, which
        // valid Groovy does not have; tokens still tile and nothing fails.
        end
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
            for mut t in tokenize_with(&src[gap_start..a], GROOVY_TOKENIZER) {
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
