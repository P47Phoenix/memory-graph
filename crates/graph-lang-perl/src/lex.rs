//! Perl lexing: the shared tokenizer between the forms it cannot lex,
//! which are found here first and emitted as one token each.
//!
//! Perl cannot be lexed without running it, so this lexer guesses the way
//! Perl's own does and backs off where a guess fails:
//!
//! - strings `"..."`, `'...'`, `` `...` `` (backslash escapes, no nesting:
//!   Perl finds the closing delimiter first): one Literal;
//! - quote-like operators `q qq qw qx m qr s tr y` with any delimiter
//!   (brackets nest; `s{...}{...}` and `tr[...][...]` take a second part
//!   after optional whitespace), with their flags: one Literal;
//! - a regex `/.../flags` where an operand is expected (never past the end
//!   of its line, unless its flags hold `x` and it closes within
//!   [`MAX_EXTENDED`] bytes): one Literal;
//! - heredocs `<<"EOF"`, `<<'EOF'`, `<< "EOF"`, `<<~EOF`, `<<EOF`,
//!   `<<\EOF`: the opener one Literal and its body (next line through the
//!   terminator line) another; several on a line take the following bodies
//!   in order;
//! - a `format NAME =` picture body through its `.` line: one Literal;
//! - a prototype `($$;@)` after `sub NAME` or `sub`: one Literal;
//! - named variables `$x`, `@x`, `$Foo::x`, `$#x`, and `%x`, `&x`, `*x`
//!   where an operand is expected: each sigil byte one token (Punctuation
//!   `$`, `#`; Operator `@`, `%`, `&`, `*`) and the name left to the
//!   shared tokenizer (an Identifier, so a search for `x` finds `$x`,
//!   `@x` and `$#x`), as the fallback tokenizer has them; the scanner
//!   reads each as one token again ([`Fused`]);
//! - nameless variables `$#`, `$1`, `$^W` and the punctuation
//!   variables (`$'`, `$"`, `$/`, `$;`, `$]`, `$$`, ...): one Identifier
//!   (`$(`, `$)` and `$[` only before an operator or a closing `;`, `,`,
//!   `)`, `]` or `}`, and `${` and `$}` never, so prototypes and blocks
//!   keep their brackets);
//! - comments `# ...`, POD from a line starting `=word` through the line
//!   starting `=cut` (or the end), and everything after a line `__END__` or
//!   `__DATA__`: one Comment each;
//! - an old package separator `'` (`Foo'Bar`, `isn't` in code): one
//!   Punctuation.
//!
//! Where an operand is expected (at the start, after an operator, an
//! opening bracket, a block's `}` or a word such as `split`, `if`,
//! `return`, `and`), `/` opens a regex and `<<` a heredoc; after a value
//! (`$x / 2`, `1 << $n`, `$h{a} / 2`) they are operators, except a heredoc
//! with no space before its id whose terminator line exists
//! (`print $fh <<"EOT";`). A quote-like word is an operator only when it is not
//! a method (`->s`), a sub name (`sub y`), a hash key (`y =>`, `$h{s}`) or
//! a file test (`-s $f`).
//!
//! Errors: only a quoted heredoc (`<<"EOF"`, `<<'EOF'`, `<<~"EOF"`) with no
//! terminator line, which cannot be a misreading. Every other form that
//! does not close backs off: an unclosed string quote is one Punctuation
//! (and that quote opens no more strings, since none can close), an
//! unclosed quote-like operator or regex is a plain word or operator, and
//! from then on such forms must close on their line. POD and data without
//! an end run to the end of the input, as in Perl. Lexing is linear.
use graph_core::tokenizer::tokenize_with;
use graph_core::{Span, TokenClass, TokenDecl};
use std::collections::HashMap;

use crate::PERL_TOKENIZER;

/// Words after which an operand is expected.
const EXPR_WORDS: &[&[u8]] = &[
    b"if", b"unless", b"while", b"until", b"and", b"or", b"not", b"xor", b"return", b"print",
    b"push", b"unshift", b"split", b"grep", b"map", b"join", b"sort", b"die", b"warn", b"eq",
    b"ne", b"lt", b"gt", b"le", b"ge", b"cmp", b"x", b"when", b"foreach", b"for", b"elsif",
    b"else", b"do", b"eval", b"my", b"our", b"local", b"defined", b"ref", b"scalar", b"lc", b"uc",
    b"say", b"printf", b"croak", b"confess", b"ok", b"is", b"like", b"unlike",
];

/// Quote-like operators.
const QUOTE_WORDS: &[&[u8]] = &[b"q", b"qq", b"qw", b"qx", b"m", b"qr", b"s", b"tr", b"y"];

/// Bytes a `/.../x` regex may span past its first line.
const MAX_EXTENDED: usize = 8192;

/// Characters a prototype is made of.
const PROTO: &[u8] = b"$@%&*;\\[]+_ \t";

/// A named variable as the scanner reads it: its byte range (`$x`,
/// `@Foo::x`, `$#x`) and the class of the one token it was before its
/// sigil and name became separate tokens.
pub type Fused = (usize, usize, TokenClass);

/// Perl tokens, whether a form was left unterminated, and the named
/// variables (in order).
pub fn tokenize(src: &str) -> (Vec<TokenDecl>, bool, Vec<Fused>) {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        regions: Vec::new(),
        error: false,
        last: Last::Start,
        last_word: (0, 0),
        space: false,
        arrow: false,
        sub_next: false,
        var_end: usize::MAX,
        braces: Vec::new(),
        pending: Vec::new(),
        no_regex_until: 0,
        no_quote_until: 0,
        quote_line_only: false,
        dead_quotes: [false; 3],
        lines: None,
        eol: (usize::MAX, 0),
        slashes: None,
        fused: Vec::new(),
    };
    lx.run();
    (assemble(src, &lx.regions), lx.error, lx.fused)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Last {
    Start,
    Op,
    Value,
    /// A word: `expr` if an operand follows it, `ident` for a plain name.
    Word {
        expr: bool,
        ident: bool,
    },
}

struct Heredoc {
    id: Vec<u8>,
    indent: bool,
}

/// A line: its start, the end of its content (trailing whitespace dropped)
/// and its end (its `\n`, or the input end).
#[derive(Clone, Copy)]
struct LineAt {
    start: usize,
    content_end: usize,
    end: usize,
}

/// Lines by content (`exact`) and by content without leading whitespace
/// (`trimmed`), built on the first heredoc.
struct LineIndex<'a> {
    exact: HashMap<&'a [u8], Vec<LineAt>>,
    trimmed: HashMap<&'a [u8], Vec<LineAt>>,
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    regions: Vec<(usize, usize, TokenClass)>,
    error: bool,
    last: Last,
    last_word: (usize, usize),
    space: bool,
    /// The last lexeme was `->`.
    arrow: bool,
    /// The last word was `sub`: the next word is its name.
    sub_next: bool,
    /// Where the last variable ends (a `{` there is a subscript).
    var_end: usize,
    /// Open braces: whether each is a subscript.
    braces: Vec<bool>,
    pending: Vec<Heredoc>,
    no_regex_until: usize,
    no_quote_until: usize,
    quote_line_only: bool,
    /// `"`, `'`, `` ` `` that failed to close: they open no more strings.
    dead_quotes: [bool; 3],
    lines: Option<LineIndex<'a>>,
    eol: (usize, usize),
    /// Unescaped `/` positions and line-final `;` positions, found on the
    /// first extended regex.
    slashes: Option<(Vec<usize>, Vec<usize>)>,
    fused: Vec<Fused>,
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

fn line_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |p| i + p)
}

fn trim_end(b: &[u8], start: usize, mut end: usize) -> usize {
    while end > start && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

fn closer(c: u8) -> u8 {
    match c {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        c => c,
    }
}

impl<'a> Lexer<'a> {
    /// The byte length of the word character at `i` (a letter, digit or
    /// `_`), or 0.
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

    fn value(&mut self) {
        self.last = Last::Value;
        self.space = false;
        self.arrow = false;
        self.sub_next = false;
    }

    fn op(&mut self) {
        self.last = Last::Op;
        self.space = false;
        self.arrow = false;
        self.sub_next = false;
    }

    fn strict(&self) -> bool {
        match self.last {
            Last::Start | Last::Op => true,
            Last::Word { expr, .. } => expr,
            Last::Value => false,
        }
    }

    fn command_arg(&self, next: usize) -> bool {
        matches!(self.last, Last::Word { ident: true, .. })
            && self.space
            && self.b.get(next).is_some_and(|c| !c.is_ascii_whitespace())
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
            let c = b[i];
            i = match c {
                b'\n' => {
                    self.space = true;
                    if self.pending.is_empty() {
                        i + 1
                    } else {
                        self.bodies(i + 1)
                    }
                }
                b' ' | b'\t' | b'\r' | 0x0b | 0x0c => {
                    self.space = true;
                    i + 1
                }
                b'#' => {
                    let end = trim_end(b, i, self.eol(i));
                    self.push(i, end, TokenClass::Comment);
                    end
                }
                b'"' | b'`' => self.string(i),
                b'\'' => {
                    let sep = i > 0
                        && is_word(b[i - 1])
                        && b.get(i + 1).is_some_and(|&c| is_word_start(c))
                        && matches!(self.last, Last::Word { .. })
                        && !self.space;
                    if sep {
                        self.push(i, i + 1, TokenClass::Punctuation);
                        self.op();
                        i + 1
                    } else {
                        self.string(i)
                    }
                }
                b'$' => self.scalar(i),
                b'@' => self.sigil(i, true),
                b'%' | b'&' | b'*' => self.sigil(i, false),
                b'/' => self.slash(i),
                b'<' if b.get(i + 1) == Some(&b'<') => self.heredoc(i),
                b'-' if b.get(i + 1) == Some(&b'>') => {
                    self.op();
                    self.arrow = true;
                    i + 2
                }
                b'{' => {
                    // A subscript or dereference (`$h{a}`, `$x->{a}`,
                    // `$a[0]{b}`, `${name}`) ends in a value; any other
                    // brace is a block (or an anonymous hash), after which
                    // a statement, so a term, may start.
                    let subscript = self.arrow
                        || (i > 0 && b"]}$@%&*".contains(&b[i - 1]))
                        || (i > 0 && self.var_end == i);
                    self.braces.push(subscript);
                    self.op();
                    i + 1
                }
                b'}' => {
                    if self.braces.pop() == Some(false) {
                        self.op();
                    } else {
                        self.value();
                    }
                    i + 1
                }
                b')' | b']' => {
                    self.value();
                    i + 1
                }
                b'(' if self.sub_next => self.prototype(i),
                _ if self.ws(i) > 0 => self.word(i),
                c if c.is_ascii_digit() => {
                    let mut j = i;
                    while j < n && (is_word(b[j]) || (b[j] == b'.' && b.get(j + 1) != Some(&b'.')))
                    {
                        j += 1;
                    }
                    self.value();
                    j
                }
                _ => {
                    self.op();
                    i + 1
                }
            };
        }
        if !self.pending.is_empty() {
            // Quoted heredocs opened on the last line have no body.
            self.error = true;
            self.pending.clear();
        }
    }

    /// POD (`=word` at a line start through `=cut`), `__END__` / `__DATA__`.
    fn line_form(&mut self, i: usize) -> Option<usize> {
        let b = self.b;
        let n = b.len();
        if b[i] == b'=' && b.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic()) {
            let mut j = self.eol(i);
            let cut =
                |s: usize| b[s..].starts_with(b"=cut") && b.get(s + 4).is_none_or(|&c| !is_word(c));
            if !cut(i) {
                while j < n {
                    let s = j + 1;
                    let e = line_end(b, s);
                    if cut(s) {
                        j = e;
                        break;
                    }
                    j = e;
                }
            }
            let end = trim_end(b, i, j.min(n));
            self.push(i, end, TokenClass::Comment);
            return Some(j.min(n));
        }
        for marker in [&b"__END__"[..], b"__DATA__"] {
            if b[i..].starts_with(marker)
                && b.get(i + marker.len())
                    .is_none_or(|c| c.is_ascii_whitespace())
            {
                self.push(i, trim_end(b, i, n), TokenClass::Comment);
                return Some(n);
            }
        }
        None
    }

    /// Heredoc bodies from `pos`; returns the offset to go on from.
    fn bodies(&mut self, mut pos: usize) -> usize {
        let n = self.b.len();
        let pending = std::mem::take(&mut self.pending);
        for h in pending {
            match self.terminator(pos, &h.id, h.indent) {
                Some(l) => {
                    let start = pos
                        + self.b[pos..l.content_end]
                            .iter()
                            .take_while(|c| c.is_ascii_whitespace())
                            .count();
                    self.push(start, l.content_end, TokenClass::Literal);
                    if l.end >= n {
                        return n;
                    }
                    pos = l.end + 1;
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
        pos
    }

    fn terminator(&mut self, pos: usize, id: &[u8], indent: bool) -> Option<LineAt> {
        let b = self.b;
        let idx = self.lines.get_or_insert_with(|| {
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
        });
        let lines = if indent {
            idx.trimmed.get(id)?
        } else {
            idx.exact.get(id)?
        };
        let k = lines.partition_point(|l| l.start < pos);
        lines.get(k).copied()
    }

    /// A `"`, `'` or `` ` `` string at `i`.
    fn string(&mut self, i: usize) -> usize {
        let b = self.b;
        let q = b[i];
        let slot = match q {
            b'"' => 0,
            b'\'' => 1,
            _ => 2,
        };
        if !self.dead_quotes[slot] {
            let (end, ok) = self.delimited(i + 1, q, q, b.len());
            if ok {
                self.push(i, end, TokenClass::Literal);
                self.value();
                return end;
            }
            // No later quote of this kind can close: it opens nothing more.
            self.dead_quotes[slot] = true;
        }
        self.push(i, i + 1, TokenClass::Punctuation);
        self.op();
        i + 1
    }

    /// `$name`, `$Foo::x`, `$::x`, `$#x`, `$#`, `$^W`, `$1`, `$'` and the
    /// other punctuation variables, else `$` alone.
    fn scalar(&mut self, i: usize) -> usize {
        let b = self.b;
        let named =
            |k: usize| self.ws(k) > 0 || (b.get(k) == Some(&b':') && b.get(k + 1) == Some(&b':'));
        if named(i + 1) {
            let end = self.name_end(i + 1);
            self.sigiled(i, i + 1, end);
            return end;
        }
        if b.get(i + 1) == Some(&b'#') && self.ws(i + 2) > 0 {
            // `$#array`.
            let end = self.name_end(i + 2);
            self.sigiled(i, i + 2, end);
            return end;
        }
        let end = match b.get(i + 1) {
            // `$#{expr}`, `$#$ref`: the `$#` part.
            Some(b'#') => i + 2,
            Some(b'^')
                if b.get(i + 2)
                    .is_some_and(|c| c.is_ascii_uppercase() || b"[]^_?\\".contains(c)) =>
            {
                i + 3
            }
            Some(c) if c.is_ascii_digit() => {
                let mut j = i + 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                j
            }
            Some(b'$') => {
                // `$$` (the process id) unless a name or block follows.
                match b.get(i + 2) {
                    Some(&c) if self.ws(i + 2) > 0 || c == b'{' || c == b'$' || c == b':' => {
                        self.push(i, i + 1, TokenClass::Punctuation);
                        self.op();
                        return i + 1;
                    }
                    _ => i + 2,
                }
            }
            Some(c) if b"&`'+!@/\\,;.<>]0_\"?|~=-:%".contains(c) => i + 2,
            // `$)` / `$(` (effective / real group id) and `$[` (the array
            // base) only where a term ends (`split " ", $);`, `$) == 0`,
            // `$[;`), so `prototype($) {` keeps its bracket.
            Some(b')' | b'(' | b'[')
                if {
                    let k = i
                        + 2
                        + b[i + 2..]
                            .iter()
                            .take_while(|c| c.is_ascii_whitespace())
                            .count();
                    b.get(k).is_some_and(|c| b";,}?:=!<>.)]".contains(c))
                } =>
            {
                i + 2
            }
            _ => {
                self.op();
                return i + 1;
            }
        };
        self.push(i, end, TokenClass::Identifier);
        self.var_end = end;
        self.value();
        end
    }

    /// A named variable: each sigil byte in `a..k` is its own token (as the
    /// shared tokenizer makes them), the name `k..end` is left to it, and
    /// the whole is recorded for the scanner as one Identifier.
    fn sigiled(&mut self, a: usize, k: usize, end: usize) {
        for j in a..k {
            let c = if b"@%&*".contains(&self.b[j]) {
                TokenClass::Operator
            } else {
                TokenClass::Punctuation
            };
            self.push(j, j + 1, c);
        }
        self.fused.push((a, end, TokenClass::Identifier));
        self.var_end = end;
        self.value();
    }

    /// End of a name with `::` package separators from `j`.
    fn name_end(&self, mut j: usize) -> usize {
        let b = self.b;
        loop {
            while let l @ 1.. = self.wl(j) {
                j += l;
            }
            if b[j..].starts_with(b"::") {
                j += 2;
                continue;
            }
            return j;
        }
    }

    /// `@name` (always) or `%name` / `&name` / `*name` where an operand is
    /// expected; else the character alone.
    fn sigil(&mut self, i: usize, always: bool) -> usize {
        let b = self.b;
        let name = b
            .get(i + 1)
            .is_some_and(|&c| self.ws(i + 1) > 0 || (c == b':' && b.get(i + 2) == Some(&b':')));
        if name && (always || self.strict()) {
            let end = self.name_end(i + 1);
            self.sigiled(i, i + 1, end);
            return end;
        }
        self.op();
        i + 1
    }

    /// A prototype `($$;@)` at `i` after `sub` or `sub NAME`, else `(`.
    fn prototype(&mut self, i: usize) -> usize {
        let b = self.b;
        let e = self.eol(i).min(i + 64);
        if let Some(p) = b[i + 1..e].iter().position(|&c| c == b')') {
            if b[i + 1..i + 1 + p].iter().all(|c| PROTO.contains(c)) {
                let end = i + p + 2;
                self.push(i, end, TokenClass::Literal);
                self.op();
                return end;
            }
        }
        self.op();
        i + 1
    }

    fn word(&mut self, i: usize) -> usize {
        let b = self.b;
        let j = self.name_end(i);
        let w = &b[i..j];
        let after_sub = self.sub_next;
        let file_test = w.len() == 1
            && i > 0
            && b[i - 1] == b'-'
            && b.get(j).is_none_or(|c| c.is_ascii_whitespace());
        // `\s` in a regex read as code (a regex this lexer did not see) is
        // an escape, not `s///`.
        let escaped = i > 0 && b[i - 1] == b'\\';
        if !self.arrow
            && !after_sub
            && !file_test
            && !escaped
            && QUOTE_WORDS.contains(&w)
            && i >= self.no_quote_until
        {
            if let Some(end) = self.quote_like(i, j) {
                self.push(i, end, TokenClass::Literal);
                self.value();
                return end;
            }
        }
        if w == b"format" && !self.arrow && matches!(self.last, Last::Start | Last::Op) {
            if let Some(end) = self.format(j) {
                return end;
            }
        }
        let expr = EXPR_WORDS.contains(&w);
        self.last = Last::Word { expr, ident: !expr };
        self.last_word = (i, j);
        self.space = false;
        self.arrow = false;
        self.sub_next = w == b"sub" && !after_sub;
        if after_sub {
            // `sub NAME (` : a prototype may follow the name.
            self.sub_next = false;
            let mut k = j;
            while k < b.len() && (b[k] == b' ' || b[k] == b'\t') {
                k += 1;
            }
            if b.get(k) == Some(&b'(') {
                let end = self.prototype(k);
                if end > k + 1 {
                    // `prototype` emitted the literal; the name before it
                    // is a gap token.
                    return end;
                }
                self.last = Last::Op;
                return k;
            }
        }
        j
    }

    /// A quote-like operator whose word is `[i, j)`: its end, or `None` when
    /// this is not one (no delimiter, a hash key) or it does not close.
    fn quote_like(&mut self, i: usize, j: usize) -> Option<usize> {
        let b = self.b;
        let n = b.len();
        let mut d = j;
        while d < n && (b[d] == b' ' || b[d] == b'\t') {
            d += 1;
        }
        let spaced = d > j;
        let open = *b.get(d)?;
        let bad = !open.is_ascii_graphic()
            || is_word(open)
            || b";)]}>".contains(&open)
            || (open == b'=' && (spaced || matches!(b.get(d + 1), Some(b'>' | b'=' | b'~'))))
            || (open == b'#' && spaced)
            || (open == b'-' && b.get(d + 1) == Some(&b'>'));
        if bad {
            return None;
        }
        let limit = if self.quote_line_only { self.eol(d) } else { n };
        let close = closer(open);
        let (mut end, ok) = self.delimited(d + 1, open, close, limit);
        let two = matches!(&b[i..j], b"s" | b"tr" | b"y");
        let mut ok = ok;
        if ok && two {
            if open != close {
                // `s{a} {b}`: a second bracketed (or other) part after
                // optional whitespace.
                let mut k = end;
                while k < limit && b[k].is_ascii_whitespace() {
                    k += 1;
                }
                match b.get(k) {
                    Some(&o)
                        if k < limit
                            && o.is_ascii_graphic()
                            && !is_word(o)
                            && !b";)]}>".contains(&o) =>
                    {
                        let (e2, ok2) = self.delimited(k + 1, o, closer(o), limit);
                        end = e2;
                        ok = ok2;
                    }
                    _ => ok = false,
                }
            } else {
                let (e2, ok2) = self.delimited(end, open, close, limit);
                end = e2;
                ok = ok2;
            }
        }
        if !ok {
            // Not on this line again; on later lines only where it closes
            // on its own line.
            self.no_quote_until = self.eol(d);
            self.quote_line_only = true;
            return None;
        }
        if matches!(&b[i..j], b"m" | b"qr" | b"s" | b"tr" | b"y") {
            while end < n && b[end].is_ascii_alphabetic() {
                end += 1;
            }
        }
        Some(end)
    }

    /// A body from `j` closing at `close` outside nested `open`...`close`
    /// pairs (when they differ), skipping backslash escapes: its end and
    /// whether it closed before `limit`.
    fn delimited(&self, mut j: usize, open: u8, close: u8, limit: usize) -> (usize, bool) {
        let b = self.b;
        let mut nest = 0usize;
        while j < limit {
            let c = b[j];
            if c == b'\\' {
                j += 2;
                continue;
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

    /// A regex where an operand is expected, else `/`.
    fn slash(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        if b.get(i + 1) == Some(&b'/') && !self.strict() {
            // `//` (defined-or) after a value.
            self.op();
            return i + 2;
        }
        let allowed = (self.strict() || (self.command_arg(i + 1) && b.get(i + 1) != Some(&b'=')))
            && i >= self.no_regex_until;
        if allowed {
            let limit = self.eol(i);
            let (mut end, mut ok) = self.delimited(i + 1, b'/', b'/', limit);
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
        self.op();
        i + 1
    }

    /// A `/.../x` regex from `i` that runs past its line (`limit`): its end
    /// (before the flags) when the first unescaped `/` after `i` is on a
    /// later line, within [`MAX_EXTENDED`] bytes, followed by flags holding
    /// `x`, and no line in between ends with `;` (as statements do). The
    /// slashes and line-final `;`s are found once per file, so each attempt
    /// is two binary searches.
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
                    b'\n' => {
                        semis.extend(last_semi.take());
                    }
                    c if c.is_ascii_whitespace() => {}
                    _ => last_semi = None,
                }
            }
            (v, semis)
        });
        let k = slashes.partition_point(|&s| s <= i);
        let close = *slashes.get(k)?;
        if close <= limit || close - i > MAX_EXTENDED {
            return None;
        }
        let s = semis.partition_point(|&s| s <= i);
        if semis.get(s).is_some_and(|&s| s < close) {
            return None;
        }
        // Flags: a few letters (bounded, as several attempts can share
        // this `close`).
        let mut f = close + 1;
        while f < b.len() && f <= close + 16 && b[f].is_ascii_alphabetic() {
            f += 1;
        }
        b[close + 1..f].contains(&b'x').then_some(close + 1)
    }

    /// A heredoc opener at `i`, else `<<`.
    fn heredoc(&mut self, i: usize) -> usize {
        let b = self.b;
        let n = b.len();
        let strict = self.strict();
        // After a value (`print $fh <<"EOT";`, `print {$fh} <<EOT;`) a
        // heredoc is taken only with no space before its id and only when
        // its terminator line exists; otherwise `<<` is a shift (`1 << 3`,
        // `$n << $m`) and never an error.
        let after_value = !(strict || self.command_arg(i + 2));
        let mut j = i + 2;
        let indent = b.get(j) == Some(&b'~');
        if indent {
            j += 1;
        }
        let mut k = j;
        while k < n && (b[k] == b' ' || b[k] == b'\t') {
            k += 1;
        }
        if after_value && k > j {
            self.op();
            return i + 2;
        }
        let (id, end, quoted) = match b.get(k) {
            Some(&q) if q == b'"' || q == b'\'' || q == b'`' => {
                let e = self.eol(k).min(k + 257);
                match b[k + 1..e].iter().position(|&c| c == q) {
                    Some(p) => (b[k + 1..k + 1 + p].to_vec(), k + p + 2, true),
                    None => {
                        self.op();
                        return i + 2;
                    }
                }
            }
            Some(b'\\') if k == j && self.ws(k + 1) > 0 => {
                let e = self.name_end(k + 1);
                (b[k + 1..e].to_vec(), e, false)
            }
            Some(_) if k == j && self.ws(k) > 0 => {
                let mut e = k;
                while let l @ 1.. = self.wl(e) {
                    e += l;
                }
                (b[k..e].to_vec(), e, false)
            }
            _ => {
                self.op();
                return i + 2;
            }
        };
        let body = (self.eol(i) + 1).min(n);
        let exists = body < n && self.terminator(body, &id, indent).is_some();
        if !exists && !(quoted && strict) {
            self.op();
            return i + 2;
        }
        self.push(i, end, TokenClass::Literal);
        self.pending.push(Heredoc { id, indent });
        self.value();
        end
    }

    /// `format [NAME] =` from `j` (after a `format` at a statement start,
    /// also after a block's `}`) to the end of its line: emits the picture
    /// body through its `.` line and returns its end (the header stays
    /// code). The header is read forward and stops at the first byte that
    /// does not fit (`format x y`, `format => 1`), so a run of `format`
    /// words that are not formats costs a few bytes each: linear.
    fn format(&mut self, j: usize) -> Option<usize> {
        let b = self.b;
        let n = b.len();
        let blank = |k: &mut usize| {
            while *k < n && matches!(b[*k], b' ' | b'\t') {
                *k += 1;
            }
        };
        let mut k = j;
        blank(&mut k);
        while k < n && (is_word(b[k]) || b[k] == b':') {
            k += 1;
        }
        blank(&mut k);
        if b.get(k) != Some(&b'=') {
            return None;
        }
        k += 1;
        blank(&mut k);
        if b.get(k) == Some(&b'\r') {
            k += 1;
        }
        if b.get(k) != Some(&b'\n') {
            return None;
        }
        let e = k;
        // The picture lines through a line holding only `.`.
        let mut s = e + 1;
        loop {
            let le = line_end(b, s);
            if trim_end(b, s, le) == s + 1 && b[s] == b'.' {
                self.push(e + 1, s + 1, TokenClass::Literal);
                self.op();
                return Some(s + 1);
            }
            if le >= n {
                self.push(e + 1, trim_end(b, e + 1, n), TokenClass::Literal);
                self.op();
                return Some(n);
            }
            s = le + 1;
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
            for mut t in tokenize_with(&src[gap_start..a], PERL_TOKENIZER) {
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
