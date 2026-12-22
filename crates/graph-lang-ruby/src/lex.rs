//! Ruby lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each:
//!
//! - strings `"..."`, `'...'` and commands `` `...` ``, whole even when an
//!   interpolation `#{...}` inside holds quotes, braces, other strings,
//!   regexes, percent or char literals or comments (its code is lexed as
//!   code is, then dropped): one Literal;
//! - percent literals `%w[]`, `%i()`, `%q{}`, `%Q<>`, `%r{}`, `%x()`,
//!   `%s()`, `%()` with any delimiter (brackets nest): one Literal;
//! - regex literals `/.../flags` where an operand is expected (never past
//!   the end of their line, unless the flags hold `x`, the body closes
//!   within [`MAX_EXTENDED`] bytes and no line in between ends with `;`):
//!   one Literal;
//! - heredocs: the opener (`<<EOS`, `<<-EOS`, `<<~EOS`, quoted forms) is
//!   one Literal and its body, from the next line through the terminator
//!   line, another (several heredocs on one line take the following bodies
//!   in order);
//! - quoted and operator symbols `:"..."`, `:+`, `:[]=`: one Literal; a
//!   char literal `?c`, `?\n`: one Literal;
//! - named symbols and variables `:name`, `:name?`, `@ivar`, `@@cvar`,
//!   `$global`: each sigil byte one token (Punctuation `:`, `$`; Operator
//!   `@`) and the name left to the shared tokenizer (an Identifier, so a
//!   search for `name` finds `:name` and `@name`), as the fallback
//!   tokenizer has them; the scanner reads each as one token again
//!   ([`Fused`]);
//! - nameless globals `$1`, `$'`, `$"`, `$~`, `$-w`: one Identifier;
//! - comments `# ...`, `=begin` ... `=end` blocks and everything after a
//!   line `__END__`: one Comment each.
//!
//! Whether `/`, `%`, `?`, `<<` and `:` open a literal depends on the
//! previous lexeme: they do where an operand is expected (at the start of a
//! line, after an operator, an opening bracket or a keyword such as `if` or
//! `return`), and after a method name followed by a space when no space
//! follows (`puts /x/`, `foo %w[a]`, `puts <<EOS`), as Ruby reads them;
//! after a value (`a / b`, `x % 2`) they are operators. Right after `def`
//! (and `def self.`) an operator is a method name (`def /(o)`, `def <<(x)`,
//! `` def `(cmd) ``).
//!
//! Errors: an unterminated string, command, symbol string, `=begin`
//! block, or `<<~`/`<<-`/quoted heredoc opened where an operand is
//! expected. Forms recognised by a guess back off instead: a regex that
//! does not close on its line, a percent literal that does not close, an
//! interpolation that does not close (its `#{` is text), or a bare
//! `<<NAME` (or one after a method name) with no terminator line stay
//! plain tokens. Lexing is linear: a failed regex or percent literal is not
//! retried before the end of the line (or input) it scanned, interpolations
//! nested more than [`MAX_TEMPLATE_DEPTH`] deep fail, and once one fails to
//! close, every `#{` up to the end of the scan it failed in (its line for a
//! regex, the rest of the input for a string) is text.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};
use std::collections::HashMap;

use crate::RUBY_TOKENIZER;

/// Deepest string-in-interpolation nesting lexed as one literal.
pub const MAX_TEMPLATE_DEPTH: usize = 32;

/// Keywords after which an operand is expected. (`p`, often a local
/// variable, is not one: like any method name, `p /x/` takes a regex and
/// `p / 2` divides.)
const EXPR_KEYWORDS: &[&[u8]] = &[
    b"if", b"unless", b"while", b"until", b"and", b"or", b"not", b"return", b"when", b"case",
    b"then", b"else", b"elsif", b"do", b"begin", b"in", b"yield", b"break", b"next", b"puts",
    b"print", b"rescue", b"ensure",
];

/// Keywords that are values (an operator follows them).
const VALUE_KEYWORDS: &[&[u8]] = &[
    b"self",
    b"nil",
    b"true",
    b"false",
    b"end",
    b"__FILE__",
    b"__LINE__",
    b"__ENCODING__",
    b"__method__",
    b"super",
    b"redo",
    b"retry",
];

/// Operator method names a symbol (`:<=>`) or `def` can carry, longest
/// first.
pub const OPERATOR_NAMES: &[&str] = &[
    "[]=", "[]", "<=>", "===", "==", "=~", "!=", "!~", "**", "+@", "-@", "~@", "!@", "<<", ">>",
    "<=", ">=", "+", "-", "*", "/", "%", "<", ">", "!", "~", "&", "|", "^", "`",
];

/// A sigiled name as the scanner reads it: its byte range (`$x`, `@x`,
/// `:name?`) and the class of the one token it was before its sigil and
/// name became separate tokens.
pub type Fused = (usize, usize, TokenClass);

/// Ruby tokens, whether a form was left unterminated, and the sigiled
/// names (in order).
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool, Vec<Fused>) {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        regions: Vec::new(),
        error: false,
        off_until: 0,
        last: Last::Start,
        last_word: (0, 0),
        space: false,
        cont: false,
        def_state: Def::None,
        pending: Vec::new(),
        no_regex_until: 0,
        no_pct_until: 0,
        pct_line_only: false,
        lines: None,
        eol: (usize::MAX, 0),
        depth: 0,
        limit: src.len(),
        fused: Vec::new(),
        slashes: None,
    };
    lx.run();
    (assemble(src, &lx.regions), lx.error, lx.fused)
}

/// The previous lexeme, as far as the operand rules need it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Last {
    /// Start of input or of a line.
    Start,
    /// An operator, separator or opening bracket.
    Op,
    /// A literal, variable or closing bracket.
    Value,
    /// A word: `expr` if an operand follows it (`if`, `return`), `ident`
    /// if it is a plain name (a method may take an argument after it).
    Word { expr: bool, ident: bool },
}

/// Where a `def` header is: an operator right after `def` or `def x.` is
/// a method name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Def {
    None,
    /// Right after `def`.
    Kw,
    /// After `def x` (a `.` may follow).
    Name,
    /// After `def x.`.
    Dot,
}

/// A heredoc awaiting its body: its terminator (byte range of the source)
/// and whether the terminator may be indented (`<<-`, `<<~`).
struct Heredoc {
    id: (usize, usize),
    indent: bool,
}

/// Line starts by content, built on the first heredoc: lines by their
/// content without trailing whitespace (`exact`), and by that content
/// without leading spaces and tabs too (`trimmed`); offsets ascending.
struct LineIndex<'a> {
    exact: HashMap<&'a [u8], Vec<LineAt>>,
    trimmed: HashMap<&'a [u8], Vec<LineAt>>,
}

/// A line: its start, the end of its content (trailing whitespace
/// dropped) and its end (its `\n`, or the input end).
#[derive(Clone, Copy)]
struct LineAt {
    start: usize,
    content_end: usize,
    end: usize,
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    regions: Vec<(usize, usize, TokenClass)>,
    error: bool,
    /// No interpolation is looked for before this offset: the end of the
    /// scan an interpolation failed to close in.
    off_until: usize,
    last: Last,
    /// Byte range of the last word.
    last_word: (usize, usize),
    /// Whitespace since the last lexeme.
    space: bool,
    /// A `\` before the line break: the next line continues this one.
    cont: bool,
    def_state: Def,
    pending: Vec<Heredoc>,
    /// No regex opens before this offset (one failed to close there).
    no_regex_until: usize,
    /// No percent literal opens before this offset.
    no_pct_until: usize,
    /// Percent literals must close on their line (one failed to close).
    pct_line_only: bool,
    lines: Option<LineIndex<'a>>,
    /// The line end last computed and the earliest offset known to lie on
    /// that line, so scans to the end of one long line are not repeated.
    eol: (usize, usize),
    /// Interpolation nesting of the code being lexed (0 at top level).
    depth: usize,
    /// Where the code being lexed ends (the input end at top level; inside
    /// an interpolation, the end of the literal holding it).
    limit: usize,
    fused: Vec<Fused>,
    /// Unescaped `/` offsets and line-final `;` offsets, found on the first
    /// multi-line regex attempt.
    slashes: Option<(Vec<usize>, Vec<usize>)>,
}

/// Lexer state saved around an interpolation.
struct Saved {
    last: Last,
    last_word: (usize, usize),
    space: bool,
    cont: bool,
    def_state: Def,
    pending: Vec<Heredoc>,
    regions: usize,
    fused: usize,
    error: bool,
    no_regex_until: usize,
    no_pct_until: usize,
    pct_line_only: bool,
    limit: usize,
}

/// Bytes a `/.../x` regex may span past its first line.
const MAX_EXTENDED: usize = 8192;

/// End (exclusive) of the line holding `i`: its `\n`, or the input end.
fn line_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |p| i + p)
}

/// `end` moved back over trailing ASCII whitespace (not before `start`).
fn trim_end(b: &[u8], start: usize, mut end: usize) -> usize {
    while end > start && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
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

impl<'a> Lexer<'a> {
    /// Byte length of the name character at `i` (a letter, digit or `_`,
    /// Unicode letters and digits included), 0 for anything else.
    fn wl(&self, i: usize) -> usize {
        match self.b.get(i) {
            Some(&c) if c < 0x80 => usize::from(c.is_ascii_alphanumeric() || c == b'_'),
            Some(_) => self
                .src
                .get(i..)
                .and_then(|s| s.chars().next())
                .filter(|c| c.is_alphanumeric())
                .map_or(0, char::len_utf8),
            None => 0,
        }
    }

    /// Like [`Self::wl`], but 0 for a digit: a character a name starts with.
    fn ws(&self, i: usize) -> usize {
        if self.b.get(i).is_some_and(u8::is_ascii_digit) {
            0
        } else {
            self.wl(i)
        }
    }

    /// End of the name starting at `j`.
    fn name_end(&self, mut j: usize) -> usize {
        while let l @ 1.. = self.wl(j) {
            j += l;
        }
        j
    }

    /// A sigiled name: each sigil byte in `a..k` is its own token (as the
    /// shared tokenizer makes them), the name `k..end` is left to it, and
    /// the whole is recorded for the scanner as one token of `class`.
    fn sigiled(&mut self, a: usize, k: usize, end: usize, class: TokenClass) {
        for j in a..k {
            let c = if self.b[j] == b'@' {
                TokenClass::Operator
            } else {
                TokenClass::Punctuation
            };
            self.push(j, j + 1, c);
        }
        self.fused.push((a, end, class));
    }

    /// [`line_end`] of `i`, cached for the line.
    fn eol(&mut self, i: usize) -> usize {
        let (from, to) = self.eol;
        if from <= i && i <= to {
            return to;
        }
        let to = line_end(self.b, i);
        self.eol = (i, to);
        to
    }

    fn push(&mut self, a: usize, b: usize, class: TokenClass) {
        if a < b {
            self.regions.push((a, b, class));
        }
    }

    /// A lexeme that is a value was emitted.
    fn value(&mut self) {
        self.last = Last::Value;
        self.space = false;
        self.def_state = Def::None;
    }

    fn op(&mut self) {
        self.last = Last::Op;
        self.space = false;
    }

    /// An operand is expected here.
    fn strict(&self) -> bool {
        match self.last {
            Last::Start | Last::Op => true,
            Last::Word { expr, .. } => expr,
            Last::Value => false,
        }
    }

    /// After a plain name and a space, with no space at `next`: a method
    /// argument (`puts /x/`).
    fn command_arg(&self, next: usize) -> bool {
        matches!(self.last, Last::Word { ident: true, .. })
            && self.space
            && self.b.get(next).is_some_and(|c| !c.is_ascii_whitespace())
    }

    /// An operator here is a method name (`def /`, `def self.%`).
    fn def_name(&self) -> bool {
        matches!(self.def_state, Def::Kw | Def::Dot)
    }

    fn line_start(&self, i: usize, bom: usize) -> bool {
        i == bom || (i > 0 && self.b[i - 1] == b'\n')
    }

    fn run(&mut self) {
        let b = self.b;
        let n = b.len();
        let bom = if b.starts_with("\u{feff}".as_bytes()) {
            3
        } else {
            0
        };
        let mut i = bom;
        while i < n {
            if self.line_start(i, bom) {
                if let Some(next) = self.line_form(i) {
                    i = next;
                    continue;
                }
            }
            i = self.step(i);
        }
        // Heredocs opened on the last line have no body.
        if !self.pending.is_empty() {
            self.error = true;
            self.pending.clear();
        }
    }

    /// One lexeme (or space) at `i`; returns where the next one starts.
    fn step(&mut self, i: usize) -> usize {
        let b = self.b;
        let c = b[i];
        match c {
            b'\n' => self.newline(i),
            b' ' | b'\t' | b'\r' | 0x0b | 0x0c => {
                self.space = true;
                i + 1
            }
            b'#' => {
                let end = trim_end(b, i, line_end(b, i).min(self.limit));
                self.push(i, end, TokenClass::Comment);
                end.max(i + 1)
            }
            b'"' | b'\'' | b'`' => {
                if c == b'`' && self.def_name() {
                    self.push(i, i + 1, TokenClass::Punctuation);
                    self.def_state = Def::None;
                    self.op();
                    i + 1
                } else {
                    let (end, ok) =
                        self.delimited(i + 1, c, c, c != b'\'', self.depth, self.limit, false);
                    self.error |= !ok;
                    self.push(i, end, TokenClass::Literal);
                    self.value();
                    end
                }
            }
            b'@' => self.sigil_var(i),
            b'$' => self.global(i),
            b'?' => self.question(i),
            b':' => self.colon(i),
            b'%' => self.percent(i),
            b'/' => self.slash(i),
            b'<' if b.get(i + 1) == Some(&b'<') => self.heredoc(i),
            b'\\' => {
                if b[i + 1..].starts_with(b"\n") || b[i + 1..].starts_with(b"\r\n") {
                    self.cont = true;
                }
                self.op();
                i + 1
            }
            b')' | b']' | b'}' => {
                self.value();
                i + 1
            }
            b'.' => {
                if self.def_state == Def::Name {
                    self.def_state = Def::Dot;
                } else {
                    self.def_state = Def::None;
                }
                self.op();
                i + 1
            }
            _ if self.wl(i) > 0 => self.word(i),
            _ => {
                // An operator character (a method name after `def`).
                if self.def_name() {
                    self.def_state = Def::None;
                }
                self.op();
                i + 1
            }
        }
    }

    /// Forms that start at a line start: `=begin` blocks and `__END__`.
    fn line_form(&mut self, i: usize) -> Option<usize> {
        let b = self.b;
        let n = b.len();
        let rest = &b[i..];
        let word_end = |k: usize| b.get(i + k).is_none_or(|c| c.is_ascii_whitespace());
        if rest.starts_with(b"=begin") && word_end(6) {
            let mut j = line_end(b, i);
            while j < n {
                let s = j + 1;
                let e = line_end(b, s);
                if b[s..].starts_with(b"=end")
                    && b.get(s + 4).is_none_or(|c| c.is_ascii_whitespace())
                {
                    let end = trim_end(b, s, e);
                    self.push(i, end, TokenClass::Comment);
                    return Some(end);
                }
                j = e;
            }
            self.error = true;
            self.push(i, trim_end(b, i, n), TokenClass::Comment);
            return Some(n);
        }
        if rest.starts_with(b"__END__") && trim_end(b, i, line_end(b, i)) == i + 7 {
            self.push(i, trim_end(b, i, n), TokenClass::Comment);
            return Some(n);
        }
        None
    }

    /// A line break at `i`: heredoc bodies waiting for it are taken; returns
    /// where to go on.
    fn newline(&mut self, i: usize) -> usize {
        let mut next = i + 1;
        if !self.pending.is_empty() {
            next = self.bodies(i + 1);
        }
        if self.cont {
            self.cont = false;
            self.space = true;
        } else {
            self.last = Last::Start;
            self.space = false;
        }
        self.def_state = Def::None;
        next
    }

    /// The bodies of the pending heredocs, the first starting at `pos`;
    /// returns the position after the last terminator line (its line break,
    /// left to be read as one).
    fn bodies(&mut self, mut pos: usize) -> usize {
        let n = self.b.len();
        let pending = std::mem::take(&mut self.pending);
        for h in pending {
            match self.terminator(pos, &h) {
                Some((term_end, line_end)) => {
                    let start = pos
                        + self.b[pos..term_end]
                            .iter()
                            .take_while(|c| c.is_ascii_whitespace())
                            .count();
                    self.push(start, term_end, TokenClass::Literal);
                    pos = (line_end + 1).min(n);
                    if line_end >= n {
                        return n;
                    }
                }
                None => {
                    self.error = true;
                    let start = pos
                        + self.b[pos..]
                            .iter()
                            .take_while(|c| c.is_ascii_whitespace())
                            .count();
                    self.push(start, trim_end(self.b, start, n), TokenClass::Literal);
                    return n;
                }
            }
        }
        // `pos` is past the last terminator line's break; step back onto it
        // so the main loop reads it.
        pos.saturating_sub(1).min(n)
    }

    fn line_index(&mut self) -> &LineIndex<'a> {
        let b = self.b;
        self.lines.get_or_insert_with(|| {
            let mut exact: HashMap<&[u8], Vec<LineAt>> = HashMap::new();
            let mut trimmed: HashMap<&[u8], Vec<LineAt>> = HashMap::new();
            let mut s = 0;
            while s <= b.len() {
                let e = line_end(b, s);
                let ce = trim_end(b, s, e);
                let line = &b[s..ce];
                let at = LineAt {
                    start: s,
                    content_end: ce,
                    end: e,
                };
                exact.entry(line).or_default().push(at);
                let lead = line
                    .iter()
                    .take_while(|&&c| c == b' ' || c == b'\t')
                    .count();
                trimmed.entry(&line[lead..]).or_default().push(at);
                if e >= b.len() {
                    break;
                }
                s = e + 1;
            }
            LineIndex { exact, trimmed }
        })
    }

    /// The first terminator line of `h` starting at or after `pos`: (end of
    /// the terminator, end of its line).
    fn terminator(&mut self, pos: usize, h: &Heredoc) -> Option<(usize, usize)> {
        let b = self.b;
        let id = &b[h.id.0..h.id.1];
        let indent = h.indent;
        let idx = self.line_index();
        let starts = if indent {
            idx.trimmed.get(id)?
        } else {
            idx.exact.get(id)?
        };
        let k = starts.partition_point(|l| l.start < pos);
        let l = starts.get(k)?;
        Some((l.content_end, l.end))
    }

    fn word(&mut self, i: usize) -> usize {
        let b = self.b;
        let mut j = self.name_end(i);
        let digit = b[i].is_ascii_digit();
        // A `?` or `!` suffix (`empty?`, `save!`), not `!=`.
        if !digit && matches!(b.get(j), Some(b'?' | b'!')) && b.get(j + 1) != Some(&b'=') {
            j += 1;
        }
        let w = &b[i..j];
        let expr = !digit && EXPR_KEYWORDS.contains(&w);
        let ident = !digit && !expr && !VALUE_KEYWORDS.contains(&w);
        self.def_state = match self.def_state {
            _ if w == b"def" => Def::Kw,
            Def::Kw => Def::Name,
            _ => Def::None,
        };
        self.last = Last::Word { expr, ident };
        self.last_word = (i, j);
        self.space = false;
        j
    }

    /// `@ivar`, `@@cvar`, or an `@` operator.
    fn sigil_var(&mut self, i: usize) -> usize {
        let b = self.b;
        let k = if b.get(i + 1) == Some(&b'@') {
            i + 2
        } else {
            i + 1
        };
        if self.ws(k) > 0 {
            let j = self.name_end(k);
            self.sigiled(i, k, j, TokenClass::Identifier);
            self.value();
            return j;
        }
        self.op();
        i + 1
    }

    /// `$name`, `$1`, `$-w`, `$'` and the other punctuation globals.
    fn global(&mut self, i: usize) -> usize {
        let b = self.b;
        if self.ws(i + 1) > 0 {
            let j = self.name_end(i + 1);
            self.sigiled(i, i + 1, j, TokenClass::Identifier);
            self.value();
            return j;
        }
        let end = match b.get(i + 1) {
            Some(c) if c.is_ascii_digit() => {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                j
            }
            Some(b'-')
                if b.get(i + 2)
                    .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_') =>
            {
                i + 3
            }
            Some(c) if b"!@&`'+~=/\\,;.<>_*$?:\"0".contains(c) => i + 2,
            _ => {
                self.op();
                return i + 1;
            }
        };
        self.push(i, end, TokenClass::Identifier);
        self.value();
        end
    }

    /// `?c` / `?\n` where an operand is expected, else an operator.
    fn question(&mut self, i: usize) -> usize {
        let b = self.b;
        if self.strict() && !self.def_name() {
            let end = match b.get(i + 1) {
                Some(b'\\') => match b.get(i + 2) {
                    Some(b'u') if b.get(i + 3) == Some(&b'{') => {
                        let e = (i + 16).min(b.len());
                        b[i..e]
                            .iter()
                            .position(|&c| c == b'}' || c == b'\n')
                            .filter(|&p| b[i + p] == b'}')
                            .map(|p| i + p + 1)
                    }
                    Some(b'u')
                        if b.len() >= i + 7
                            && b[i + 3..i + 7].iter().all(u8::is_ascii_hexdigit) =>
                    {
                        Some(i + 7)
                    }
                    Some(&c) if c != b'\n' && c != b'\r' => Some(i + 2 + char_len(c)),
                    _ => None,
                },
                Some(&c) if !c.is_ascii_whitespace() => {
                    let e = i + 1 + char_len(c);
                    // `?ab` is not a char literal.
                    (!(self.wl(i + 1) > 0 && self.wl(e) > 0)).then_some(e)
                }
                _ => None,
            };
            if let Some(end) = end.filter(|&e| e <= b.len()) {
                self.push(i, end, TokenClass::Literal);
                self.value();
                return end;
            }
        }
        if self.def_name() {
            self.def_state = Def::None;
        }
        self.op();
        i + 1
    }

    /// `::`, a symbol (`:name`, `:"x"`, `:+`) where it can start, or a `:`.
    fn colon(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        if b.get(i + 1) == Some(&b':') {
            self.op();
            return i + 2;
        }
        let glued = !self.space && matches!(self.last, Last::Value | Last::Word { .. });
        if !glued && !self.def_name() {
            match b.get(i + 1) {
                Some(&c) if self.ws(i + 1) > 0 || c == b'@' || c == b'$' => {
                    let mut j = i + 1;
                    while j < n && matches!(b[j], b'@' | b'$') && j < i + 3 {
                        j += 1;
                    }
                    let k = j;
                    if self.ws(k) > 0 {
                        j = self.name_end(k);
                        match b.get(j) {
                            Some(b'?' | b'!') if b.get(j + 1) != Some(&b'=') => j += 1,
                            Some(b'=') if !matches!(b.get(j + 1), Some(b'=' | b'~' | b'>')) => {
                                j += 1
                            }
                            _ => {}
                        }
                        self.sigiled(i, k, j, TokenClass::Literal);
                        self.value();
                        return j;
                    }
                }
                Some(&q) if q == b'"' || q == b'\'' => {
                    let (end, ok) =
                        self.delimited(i + 2, q, q, q == b'"', self.depth, self.limit, false);
                    self.error |= !ok;
                    self.push(i, end, TokenClass::Literal);
                    self.value();
                    return end;
                }
                Some(_) => {
                    if let Some(name) = OPERATOR_NAMES
                        .iter()
                        .find(|o| b[i + 1..].starts_with(o.as_bytes()))
                    {
                        let end = i + 1 + name.len();
                        self.push(i, end, TokenClass::Literal);
                        self.value();
                        return end;
                    }
                }
                None => {}
            }
        }
        self.op();
        i + 1
    }

    /// A percent literal where an operand is expected, else `%`.
    fn percent(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        if self.def_name() || i < self.no_pct_until || !(self.strict() || self.command_arg(i + 1)) {
            if self.def_name() {
                self.def_state = Def::None;
            }
            self.op();
            return i + 1;
        }
        let delim_ok = |c: u8| c.is_ascii_graphic() && !c.is_ascii_alphanumeric();
        let (kind, d) = match b.get(i + 1) {
            Some(&k) if b"qQwWiIrsx".contains(&k) && b.get(i + 2).is_some_and(|&c| delim_ok(c)) => {
                (k, i + 2)
            }
            Some(&c) if delim_ok(c) && c != b'=' => (b'Q', i + 1),
            _ => {
                self.op();
                return i + 1;
            }
        };
        let open = b[d];
        let close = match open {
            b'(' => b')',
            b'[' => b']',
            b'{' => b'}',
            b'<' => b'>',
            c => c,
        };
        let interp = b"QWIrx".contains(&kind);
        let limit = if self.pct_line_only {
            self.eol(d).min(self.limit)
        } else {
            self.limit
        };
        let (mut end, ok) = self.delimited(d + 1, open, close, interp, self.depth, limit, false);
        if !ok {
            // Not on this line again; on later lines only where it closes
            // on its own line.
            self.no_pct_until = self.eol(d);
            self.pct_line_only = true;
            self.op();
            return i + 1;
        }
        if kind == b'r' {
            while end < n && b[end].is_ascii_alphabetic() {
                end += 1;
            }
        }
        self.push(i, end, TokenClass::Literal);
        self.value();
        end
    }

    /// A regex literal where an operand is expected, else `/`.
    fn slash(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        let allowed = (self.strict() || (self.command_arg(i + 1) && b.get(i + 1) != Some(&b'=')))
            && !self.def_name()
            && i >= self.no_regex_until;
        if allowed {
            let limit = self.eol(i).min(self.limit);
            let (mut end, mut ok) =
                self.delimited(i + 1, b'/', b'/', true, self.depth, limit, true);
            if !ok {
                if let Some(e) = self.extended_regex(i, limit) {
                    (end, ok) = (e, true);
                }
            }
            if ok {
                while end < n && b[end].is_ascii_alphabetic() {
                    end += 1;
                }
                self.push(i, end, TokenClass::Literal);
                self.value();
                return end;
            }
            self.no_regex_until = limit;
        }
        if self.def_name() {
            self.def_state = Def::None;
        }
        self.op();
        i + 1
    }

    /// A `/.../x` regex from `i` that runs past its line (`limit`): its end
    /// (before the flags) when the first unescaped `/` after `i` is on a
    /// later line, within [`MAX_EXTENDED`] bytes, followed by flags holding
    /// `x`, no line in between ends with `;`, and the body (with its
    /// `#{...}` and `[...]`) closes exactly there. The slashes and
    /// line-final `;`s are found once per file; each attempt checks at most
    /// [`MAX_EXTENDED`] bytes of body, and attempts are made only after a
    /// regex failed on its line (at most once per line).
    fn extended_regex(&mut self, i: usize, limit: usize) -> Option<usize> {
        let b = self.b;
        let (slashes, semis) = self.slashes.get_or_insert_with(|| {
            let (mut v, mut semis) = (Vec::new(), Vec::new());
            let mut escaped = false;
            let mut last_semi = None;
            for (k, &c) in b.iter().enumerate() {
                if c == b'/' && !escaped {
                    v.push(k);
                }
                escaped = c == b'\\' && !escaped;
                match c {
                    b';' => last_semi = Some(k),
                    b'\n' => semis.extend(last_semi.take()),
                    c if c.is_ascii_whitespace() => {}
                    _ => last_semi = None,
                }
            }
            (v, semis)
        });
        let k = slashes.partition_point(|&s| s <= i);
        let close = *slashes.get(k)?;
        if close <= limit || close - i > MAX_EXTENDED || close >= self.limit {
            return None;
        }
        let s = semis.partition_point(|&s| s <= i);
        if semis.get(s).is_some_and(|&s| s < close) {
            return None;
        }
        let mut f = close + 1;
        while f < b.len() && f <= close + 16 && b[f].is_ascii_alphabetic() {
            f += 1;
        }
        if !b[close + 1..f].contains(&b'x') {
            return None;
        }
        let (end, ok) = self.delimited(i + 1, b'/', b'/', true, self.depth, close + 1, true);
        (ok && end == close + 1).then_some(end)
    }

    /// A heredoc opener at `i` (`b[i..]` starts with `<<`), else `<<`.
    fn heredoc(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        let strict = self.strict();
        let after_class = self.last_word.1 > self.last_word.0
            && &b[self.last_word.0..self.last_word.1] == b"class"
            && matches!(self.last, Last::Word { .. });
        if self.def_name() || after_class || !(strict || self.command_arg(i + 2)) {
            if self.def_name() {
                self.def_state = Def::None;
            }
            self.op();
            return i + 2;
        }
        let mut j = i + 2;
        let indent = matches!(b.get(j), Some(b'~' | b'-'));
        if indent {
            j += 1;
        }
        let (id, end, quoted) = match b.get(j) {
            Some(&q) if q == b'"' || q == b'\'' || q == b'`' => {
                // A quoted terminator is short: look no further than 256
                // bytes (or the line end) for its closing quote.
                let e = self.eol(j).min(j + 257);
                match b[j + 1..e].iter().position(|&c| c == q) {
                    Some(p) if p > 0 => ((j + 1, j + 1 + p), j + p + 2, true),
                    _ => {
                        self.op();
                        return i + 2;
                    }
                }
            }
            Some(_) if self.ws(j) > 0 => {
                let k = self.name_end(j);
                ((j, k), k, false)
            }
            _ => {
                self.op();
                return i + 2;
            }
        };
        let h = Heredoc { id, indent };
        let body = (self.eol(i) + 1).min(n);
        let exists = body < n && self.terminator(body, &h).is_some();
        if !exists && !(strict && (quoted || indent)) {
            self.op();
            return i + 2;
        }
        self.push(i, end, TokenClass::Literal);
        self.pending.push(h);
        self.value();
        end
    }

    /// A delimited body from `j` up to `limit`: closes at `close` outside
    /// nested `open`...`close` pairs (when they differ), skipping
    /// backslash escapes and, when `interp`, `#{...}`. With `regex`, a
    /// `[...]` class does not close it. Returns its end (after the closer)
    /// and whether it closed; unterminated, it ends at `limit`.
    #[allow(clippy::too_many_arguments)]
    fn delimited(
        &mut self,
        mut j: usize,
        open: u8,
        close: u8,
        interp: bool,
        depth: usize,
        limit: usize,
        regex: bool,
    ) -> (usize, bool) {
        let b = self.b;
        let mut nest = 0usize;
        let mut class = false;
        while j < limit {
            let c = b[j];
            if c == b'\\' {
                j += 2;
                continue;
            }
            if interp && c == b'#' && b.get(j + 1) == Some(&b'{') && j >= self.off_until {
                match self.template(j + 2, depth, limit) {
                    Some(e) => j = e,
                    None => {
                        // Not closed: the `#{` is text from here on.
                        self.off_until = self.off_until.max(limit);
                        j += 2;
                    }
                }
                continue;
            }
            if regex {
                if class {
                    if c == b']' {
                        class = false;
                    }
                    j += 1;
                    continue;
                }
                if c == b'[' {
                    class = true;
                    j += 1;
                    continue;
                }
            }
            if open != close && c == open {
                nest += 1;
            } else if c == close {
                if nest == 0 {
                    return (j + 1, true);
                }
                nest -= 1;
            }
            j += 1;
        }
        (limit, false)
    }

    /// End (after the `}`) of the interpolation whose code starts at `j`,
    /// or `None` if it does not close before `limit` (or is nested too
    /// deep). Its code is lexed as code is at top level (strings, regexes,
    /// percent and char literals, comments, nested interpolations), and
    /// what it emits is dropped: the literal holding it is one token.
    fn template(&mut self, mut j: usize, depth: usize, limit: usize) -> Option<usize> {
        if depth >= MAX_TEMPLATE_DEPTH {
            return None;
        }
        let saved = Saved {
            last: self.last,
            last_word: self.last_word,
            space: self.space,
            cont: self.cont,
            def_state: self.def_state,
            pending: std::mem::take(&mut self.pending),
            regions: self.regions.len(),
            fused: self.fused.len(),
            error: self.error,
            no_regex_until: self.no_regex_until,
            no_pct_until: self.no_pct_until,
            pct_line_only: self.pct_line_only,
            limit: self.limit,
        };
        let outer_depth = self.depth;
        self.depth = depth + 1;
        self.limit = limit;
        self.last = Last::Op;
        self.space = false;
        self.cont = false;
        self.def_state = Def::None;
        let b = self.b;
        let mut braces = 0usize;
        let mut end = None;
        while j < limit {
            match b[j] {
                b'{' => {
                    braces += 1;
                    self.op();
                    j += 1;
                }
                b'}' if braces == 0 => {
                    end = Some(j + 1);
                    break;
                }
                b'}' => {
                    braces -= 1;
                    self.value();
                    j += 1;
                }
                _ => j = self.step(j),
            }
        }
        self.depth = outer_depth;
        self.limit = saved.limit;
        self.last = saved.last;
        self.last_word = saved.last_word;
        self.space = saved.space;
        self.cont = saved.cont;
        self.def_state = saved.def_state;
        // Heredocs opened in an interpolation that closed on their line take
        // the next lines as their bodies; a failed attempt's are dropped.
        let inner = std::mem::replace(&mut self.pending, saved.pending);
        if end.is_some() {
            self.pending.extend(inner);
        }
        self.regions.truncate(saved.regions);
        self.fused.truncate(saved.fused);
        self.error = saved.error;
        if end.is_none() {
            // The bytes scanned are read again as text and code: forget
            // what the attempt learnt about them.
            self.no_regex_until = saved.no_regex_until;
            self.no_pct_until = saved.no_pct_until;
            self.pct_line_only = saved.pct_line_only;
        }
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
            for mut t in tokenize_with(&src[gap_start..a], RUBY_TOKENIZER) {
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
