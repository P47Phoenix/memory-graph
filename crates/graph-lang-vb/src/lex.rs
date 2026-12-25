//! Visual Basic lexing: the shared tokenizer between the forms it cannot
//! lex, which are found here first and emitted as one token each:
//!
//! - strings `"..."` (`""` is a quote, no backslash escapes, over as many
//!   lines as they take), with the `c` of a character literal (`"a"c`), and
//!   interpolated strings `$"..."`, whole even when a hole `{...}` holds
//!   quotes or braces (its code is lexed as code is, then dropped): one
//!   Literal;
//! - comments `' ...` and `REM ...`, to the end of the line: one Comment;
//! - date literals `#1/31/2026 5:00 PM#` and based numbers `&HFF`: one
//!   Literal;
//! - a line continuation `_` and a backtick: one Punctuation.
//!
//! Visual Basic reads the typographic quotes U+201C and U+201D as `"` and
//! U+2018 and U+2019 as `'`, and so does this lexer.
//!
//! An XML literal (`<a b="1">text <%= code %></a>`, where an operand is
//! expected) is tokenized with the shared tokenizer's `markup` dialect, the
//! code between `<%=` and `%>` as code; its byte range is in
//! [`Lexed::xml`], so that the scanner takes it for one operand. A `<` whose
//! element does not close is an operator (or an attribute's bracket).
//!
//! The text of an `#If False Then` (or `#If 0 Then`) branch is not code: it
//! is in [`Lexed::disabled`], and a quote that does not close on its line is
//! one Punctuation there.
//!
//! Everything else is left to the shared tokenizer: an escaped name
//! `[Class]` is `[`, `Class`, `]`, so a search for `Class` finds it.
//!
//! The one lexical error is a string that never closes. Lexing is linear:
//! failed attempts at XML literals draw on a budget proportional to the
//! input, after which no more are tried, and once a hole does not close
//! every later `{` in a string is text.
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Span, TokenClass, TokenDecl};
use std::collections::HashMap;

use crate::VB_TOKENIZER;

/// Deepest nesting of string holes and XML embedded expressions lexed.
pub const MAX_NESTING: usize = 32;

/// Bytes a date literal may take.
const MAX_DATE: usize = 40;

/// What [`tokenize`] found.
pub struct Lexed {
    pub tokens: Vec<TokenDecl>,
    /// A string was left unterminated.
    pub error: bool,
    /// Byte ranges of the XML literals, in order.
    pub xml: Vec<(usize, usize)>,
    /// Byte ranges of their markup, without the embedded code, in order.
    pub markup: Vec<(usize, usize)>,
    /// Byte ranges of the branches that are never compiled, in order.
    pub disabled: Vec<(usize, usize)>,
}

#[derive(Clone, Copy)]
enum Kind {
    /// One token of this class.
    Token(TokenClass),
    /// Part of an XML literal: tokenized with the markup dialect.
    Markup,
}

/// Visual Basic tokens of `src`.
pub fn tokenize(src: &str) -> Lexed {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        regions: Vec::new(),
        xml: Vec::new(),
        disabled: Vec::new(),
        error: false,
        last: None,
        line_start: true,
        continued: false,
        depth: 0,
        holes_off: false,
        disabled_until: 0,
        disabled_off: false,
        budget: 4 * src.len() + 65_536,
        end_tags: None,
    };
    let mut i = 0;
    while i < lx.b.len() {
        i = lx.step(i);
    }
    Lexed {
        tokens: assemble(src, &lx.regions),
        error: lx.error,
        markup: lx
            .regions
            .iter()
            .filter(|r| matches!(r.2, Kind::Markup))
            .map(|r| (r.0, r.1))
            .collect(),
        xml: lx.xml,
        disabled: lx.disabled,
    }
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    regions: Vec<(usize, usize, Kind)>,
    xml: Vec<(usize, usize)>,
    disabled: Vec<(usize, usize)>,
    error: bool,
    /// The last word or character of code (no blanks, no comments).
    last: Option<(usize, usize)>,
    /// Nothing but blanks since the last line break.
    line_start: bool,
    /// The next line break is continued by a `_`.
    continued: bool,
    /// Nesting of string holes and embedded expressions.
    depth: usize,
    /// A string hole failed to close: later ones are text.
    holes_off: bool,
    /// The input before this offset is in a branch never compiled.
    disabled_until: usize,
    /// An `#If False` found no end: no later one is looked at.
    disabled_off: bool,
    /// Bytes failed XML attempts may still read.
    budget: usize,
    /// The last `</name` of each name, built at the first XML attempt.
    end_tags: Option<HashMap<&'a [u8], usize>>,
}

/// The byte length of the line break at `i`, or 0: a CR, LF, NEL (U+0085),
/// LS (U+2028) or PS (U+2029), which all end a Visual Basic line.
pub(crate) fn line_break(b: &[u8], i: usize) -> usize {
    match b.get(i) {
        Some(b'\n' | b'\r') => 1,
        Some(0xC2) if b.get(i + 1) == Some(&0x85) => 2,
        Some(0xE2) if b.get(i + 1) == Some(&0x80) && matches!(b.get(i + 2), Some(0xA8 | 0xA9)) => 3,
        _ => 0,
    }
}

fn line_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && line_break(b, i) == 0 {
        i += 1;
    }
    i
}

/// An XML name byte.
fn name_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':') || c >= 0x80
}

/// Words after which an operand (so an XML literal) can start.
const BEFORE_OPERAND: &[&str] = &[
    "return", "yield", "select", "then", "else", "in", "and", "or", "andalso", "orelse", "xor",
    "not", "is", "isnot", "like", "to", "let", "by", "where", "throw",
];

impl<'a> Lexer<'a> {
    fn char_at(&self, i: usize) -> Option<char> {
        self.src.get(i..).and_then(|s| s.chars().next())
    }

    /// The byte length of the word character at `i`, or 0.
    fn wl(&self, i: usize) -> usize {
        match self.b.get(i) {
            Some(&c) if c < 0x80 => usize::from(c.is_ascii_alphanumeric() || c == b'_'),
            Some(_) => self
                .char_at(i)
                .filter(|c| c.is_alphanumeric())
                .map_or(0, char::len_utf8),
            None => 0,
        }
    }

    fn word_end(&self, mut j: usize) -> usize {
        while let l @ 1.. = self.wl(j) {
            j += l;
        }
        j
    }

    /// The byte length of the double quote at `i`, or 0.
    fn dq(&self, i: usize) -> usize {
        match self.b.get(i) {
            Some(b'"') => 1,
            Some(0xE2)
                if self.b.get(i + 1) == Some(&0x80)
                    && matches!(self.b.get(i + 2), Some(0x9C | 0x9D)) =>
            {
                3
            }
            _ => 0,
        }
    }

    /// The byte length of the comment quote at `i`, or 0.
    fn sq(&self, i: usize) -> usize {
        match self.b.get(i) {
            Some(b'\'') => 1,
            Some(0xE2)
                if self.b.get(i + 1) == Some(&0x80)
                    && matches!(self.b.get(i + 2), Some(0x98 | 0x99)) =>
            {
                3
            }
            _ => 0,
        }
    }

    fn push(&mut self, a: usize, b: usize, class: TokenClass) {
        if a < b {
            self.regions.push((a, b, Kind::Token(class)));
        }
    }

    /// Emits code ending at `end` and remembers it as the last code.
    fn code(&mut self, a: usize, end: usize, class: TokenClass) -> usize {
        self.push(a, end, class);
        self.seen(a, end)
    }

    fn seen(&mut self, a: usize, end: usize) -> usize {
        self.last = Some((a, end));
        self.line_start = false;
        end
    }

    /// One lexeme (or blank) at `i`, a character boundary below the input
    /// length; returns where the next one starts (always past `i`).
    fn step(&mut self, i: usize) -> usize {
        let b = self.b;
        let l = line_break(b, i);
        if l > 0 {
            // CR LF is one break.
            let end = if b[i] == b'\r' && b.get(i + 1) == Some(&b'\n') {
                i + 2
            } else {
                i + l
            };
            self.line_start = !self.continued;
            self.continued = false;
            return end;
        }
        if self.sq(i) > 0 {
            return self.comment(i);
        }
        let q = self.dq(i);
        if q > 0 {
            return self.string(i, i + q, false);
        }
        match b[i] {
            b'$' if self.dq(i + 1) > 0 => {
                let body = i + 1 + self.dq(i + 1);
                self.string(i, body, true)
            }
            b'#' => self.hash(i),
            b'&' => self.based_number(i),
            b'`' => self.code(i, i + 1, TokenClass::Punctuation),
            b'<' => match self.xml_literal(i) {
                Some(end) => end,
                None => self.seen(i, i + 1),
            },
            _ if self.wl(i) > 0 => self.word(i),
            _ => {
                let c = self.char_at(i).unwrap_or(' ');
                let end = i + c.len_utf8();
                if c.is_whitespace() || c == '\u{feff}' {
                    end
                } else {
                    self.seen(i, end)
                }
            }
        }
    }

    fn comment(&mut self, i: usize) -> usize {
        let end = line_end(self.b, i);
        let text = self.src.get(i..end).unwrap_or_default().trim_end();
        self.push(i, i + text.len(), TokenClass::Comment);
        end
    }

    fn word(&mut self, i: usize) -> usize {
        let b = self.b;
        let end = self.word_end(i);
        let w = &b[i..end];
        let member = i > 0 && matches!(b[i - 1], b'.' | b'!' | b'[');
        if w.eq_ignore_ascii_case(b"rem") && !member {
            return self.comment(i);
        }
        if w == b"_" {
            // A continuation ends its line (a comment may follow it).
            let mut j = end;
            while matches!(b.get(j), Some(b' ' | b'\t')) {
                j += 1;
            }
            if j == b.len() || line_break(b, j) > 0 || self.sq(j) > 0 {
                self.push(i, end, TokenClass::Punctuation);
                self.continued = true;
                return end;
            }
        }
        self.seen(i, end)
    }

    /// `&HFF`, `&O17`, `&B1010` with an optional type suffix, else `&`.
    fn based_number(&mut self, i: usize) -> usize {
        let b = self.b;
        let digit: fn(&u8) -> bool = match b.get(i + 1) {
            Some(b'h' | b'H') => |c| c.is_ascii_hexdigit() || *c == b'_',
            Some(b'o' | b'O') => |c| matches!(c, b'0'..=b'7' | b'_'),
            Some(b'b' | b'B') => |c| matches!(c, b'0' | b'1' | b'_'),
            _ => return self.seen(i, i + 1),
        };
        let start = i + 2;
        let end = start + b[start..].iter().take_while(|c| digit(c)).count();
        let word = self.word_end(end);
        let suffix = &b[end..word];
        let ok = ["", "s", "i", "l", "us", "ui", "ul"]
            .iter()
            .any(|s| suffix.eq_ignore_ascii_case(s.as_bytes()));
        if end == start || !ok {
            return self.seen(i, i + 1);
        }
        self.code(i, word, TokenClass::Literal)
    }

    /// A `#`: a directive at the start of a line, a date literal, or the
    /// character.
    fn hash(&mut self, i: usize) -> usize {
        let b = self.b;
        if self.line_start && i >= self.disabled_until && !self.disabled_off && self.depth == 0 {
            if let Some(from) = self.never_compiled(i) {
                match self.branch_end(from) {
                    Some(end) => {
                        self.disabled_until = end;
                        self.disabled.push((from, end));
                    }
                    None => self.disabled_off = true,
                }
            }
        }
        // `x#` is a type character.
        let typed = i > 0 && (self.b[i - 1].is_ascii_alphanumeric() || self.b[i - 1] == b')');
        let body = b[i + 1..].iter().take(MAX_DATE);
        let len = body
            .take_while(|c| {
                c.is_ascii_digit()
                    || matches!(
                        c,
                        b' ' | b'/' | b'-' | b':' | b'.' | b'a' | b'A' | b'p' | b'P' | b'm' | b'M'
                    )
            })
            .count();
        let end = i + 1 + len;
        if !typed && b.get(end) == Some(&b'#') && b[i + 1..end].iter().any(u8::is_ascii_digit) {
            return self.code(i, end + 1, TokenClass::Literal);
        }
        self.seen(i, i + 1)
    }

    /// The first word after the `#` of a directive at `i`, and its end.
    fn directive(&self, i: usize) -> (&'a [u8], usize) {
        let b = self.b;
        // `i` may be the end of the input (`#End` with nothing after it).
        let mut j = (i + 1).min(b.len());
        while matches!(b.get(j), Some(b' ' | b'\t')) {
            j += 1;
        }
        let end = j + b[j..]
            .iter()
            .take_while(|c| c.is_ascii_alphabetic())
            .count();
        (&b[j..end], end)
    }

    /// For `#If False Then` (or `0`) at `i`, where the next line starts.
    fn never_compiled(&self, i: usize) -> Option<usize> {
        let (word, end) = self.directive(i);
        if !word.eq_ignore_ascii_case(b"if") {
            return None;
        }
        let eol = line_end(self.b, end);
        let rest = self.src.get(end..eol)?;
        let rest = rest.split('\'').next().unwrap_or_default();
        let mut words = rest.split_whitespace();
        let first = words.next()?;
        let never = first.eq_ignore_ascii_case("false") || first == "0";
        let then = words.next().is_none_or(|w| w.eq_ignore_ascii_case("then"));
        (never && then && words.next().is_none()).then_some(eol)
    }

    /// Where the branch starting at `from` ends: the start of its `#Else`,
    /// `#ElseIf` or `#End If`.
    fn branch_end(&self, from: usize) -> Option<usize> {
        let b = self.b;
        let mut nested = 0usize;
        let mut i = from;
        while i < b.len() {
            i += line_break(b, i).max(1);
            while matches!(b.get(i), Some(b' ' | b'\t' | b'\n')) {
                i += 1;
            }
            if b.get(i) == Some(&b'#') {
                let (word, end) = self.directive(i);
                if word.eq_ignore_ascii_case(b"if") {
                    nested += 1;
                } else if word.eq_ignore_ascii_case(b"end") {
                    let (next, _) = self.directive(end);
                    if next.eq_ignore_ascii_case(b"if") {
                        if nested == 0 {
                            return Some(i);
                        }
                        nested -= 1;
                    }
                } else if nested == 0
                    && (word.eq_ignore_ascii_case(b"else") || word.eq_ignore_ascii_case(b"elseif"))
                {
                    return Some(i);
                }
            }
            i = line_end(b, i);
        }
        None
    }

    /// The string from `i` whose body starts at `j`.
    fn string(&mut self, i: usize, mut j: usize, interpolated: bool) -> usize {
        let b = self.b;
        let disabled = i < self.disabled_until;
        while j < b.len() {
            let q = self.dq(j);
            if q > 0 {
                let q2 = self.dq(j + q);
                if q2 > 0 {
                    j += q + q2;
                    continue;
                }
                let mut end = j + q;
                if !interpolated && matches!(b.get(end), Some(b'c' | b'C')) && self.wl(end + 1) == 0
                {
                    end += 1;
                }
                return self.code(i, end, TokenClass::Literal);
            }
            if disabled && line_break(b, j) > 0 {
                break;
            }
            if interpolated && b[j] == b'{' {
                if b.get(j + 1) == Some(&b'{') {
                    j += 2;
                } else if let Some(end) = self.hole(j + 1) {
                    j = end;
                } else {
                    j += 1;
                }
                continue;
            }
            j += 1;
        }
        if disabled {
            // Prose in a branch never compiled: the quote alone.
            let end = i + if interpolated { 1 } else { self.dq(i) };
            return self.code(i, end, TokenClass::Punctuation);
        }
        self.error = true;
        let text = self.src.get(i..).unwrap_or_default().trim_end();
        self.code(i, i + text.len(), TokenClass::Literal);
        b.len()
    }

    /// Runs `f` as code nested in a literal: what the code sets is undone,
    /// and so is what it emits when `keep` is false or `f` fails.
    fn nested(&mut self, keep: bool, f: impl FnOnce(&mut Self) -> Option<usize>) -> Option<usize> {
        if self.depth >= MAX_NESTING {
            return None;
        }
        let (last, line_start, continued) = (self.last, self.line_start, self.continued);
        let (regions, xml, error) = (self.regions.len(), self.xml.len(), self.error);
        self.depth += 1;
        let r = f(self);
        self.depth -= 1;
        (self.last, self.line_start, self.continued) = (last, line_start, continued);
        self.xml.truncate(xml);
        self.error = error;
        if r.is_none() || !keep {
            self.regions.truncate(regions);
        }
        r
    }

    /// End (after the `}`) of the string hole whose code starts at `j`.
    fn hole(&mut self, j: usize) -> Option<usize> {
        if self.holes_off {
            return None;
        }
        let r = self.nested(false, |lx| {
            let b = lx.b;
            let mut j = j;
            let mut open = 0usize;
            while j < b.len() && !lx.holes_off {
                match b[j] {
                    b'(' | b'{' => {
                        open += 1;
                        j = lx.seen(j, j + 1);
                    }
                    b'}' if open == 0 => return Some(j + 1),
                    b')' | b'}' => {
                        open = open.saturating_sub(1);
                        j = lx.seen(j, j + 1);
                    }
                    // A format (`{d:HH:mm}`) is text.
                    b':' if open == 0 => {
                        while j < b.len() && b[j] != b'}' {
                            if lx.dq(j) > 0 || line_break(b, j) > 0 {
                                return None;
                            }
                            j += 1;
                        }
                    }
                    _ => j = lx.step(j),
                }
            }
            None
        });
        if r.is_none() {
            self.holes_off = true;
        }
        r
    }

    /// Whether an operand can start after the last code.
    fn operand_expected(&self, i: usize) -> bool {
        let Some((a, b)) = self.last else {
            return false;
        };
        let last = self.src.get(a..b).unwrap_or_default();
        match last {
            "=" | "(" | "," | "{" | "&" | "+" | ">" => true,
            // `Function(x) <li/>`, not the comparison `f(x)<y`.
            ")" => b < i,
            _ => {
                let member = a > 0 && self.b[a - 1] == b'.';
                !member && BEFORE_OPERAND.iter().any(|w| last.eq_ignore_ascii_case(w))
            }
        }
    }

    /// Whether a `</name` follows `i`.
    fn end_tag_after(&mut self, name: &[u8], i: usize) -> bool {
        let b = self.b;
        let map = self.end_tags.get_or_insert_with(|| {
            let mut map = HashMap::new();
            let mut k = 0;
            while let Some(p) = b[k..].windows(2).position(|w| w == b"</") {
                let a = k + p + 2;
                let end = a + b[a..].iter().take_while(|&&c| name_byte(c)).count();
                map.insert(&b[a..end], a);
                k = end;
            }
            map
        });
        // `</>` closes any element.
        [name, b""]
            .iter()
            .any(|n| map.get(n).is_some_and(|&at| at > i))
    }

    /// End of the XML literal at the `<` at `i`, if one starts there.
    fn xml_literal(&mut self, i: usize) -> Option<usize> {
        let b = self.b;
        let next = *b.get(i + 1)?;
        let starts = next.is_ascii_alphabetic()
            || matches!(next, b'_' | b'?' | b'!')
            || (next >= 0x80 && self.wl(i + 1) > 0);
        if !starts || i < self.disabled_until || self.budget == 0 || !self.operand_expected(i) {
            return None;
        }
        let mut reached = i;
        let r = self.nested(true, |lx| lx.xml_body(i, &mut reached));
        match r {
            Some(end) => {
                self.xml.push((i, end));
                // An operand: nothing an operand can follow.
                self.seen(end, end);
            }
            None => self.budget = self.budget.saturating_sub(reached.max(i + 1) - i),
        }
        r
    }

    /// The XML literal at `i`: its elements must nest. `reached` is where
    /// the reading stopped.
    fn xml_body(&mut self, i: usize, reached: &mut usize) -> Option<usize> {
        let b = self.b;
        let mut open: Vec<(usize, usize)> = Vec::new();
        // Where the markup not yet emitted starts.
        let mut from = i;
        let mut j = i;
        let mut prolog = false;
        loop {
            *reached = j.min(b.len());
            let rest = b.get(j..).filter(|r| !r.is_empty())?;
            let until = |close: &[u8]| {
                rest.windows(close.len())
                    .position(|w| w == close)
                    .map(|p| j + p + close.len())
            };
            let mut skip = |end: Option<usize>| {
                *reached = end.unwrap_or(b.len());
                end
            };
            let mut done = false;
            if rest.starts_with(b"<!--") {
                j = skip(until(b"-->"))?;
                done = !prolog;
            } else if rest.starts_with(b"<![CDATA[") {
                j = skip(until(b"]]>"))?;
                done = !prolog;
            } else if rest.starts_with(b"<?") {
                prolog |= rest.starts_with(b"<?xml");
                j = skip(until(b"?>"))?;
                done = !prolog;
            } else if rest.starts_with(b"<%=") {
                if open.is_empty() {
                    return None;
                }
                j = self.embedded(&mut from, j, reached)?;
            } else if rest.starts_with(b"</") {
                let end = j + 2 + rest[2..].iter().take_while(|&&c| name_byte(c)).count();
                let (a, z) = open.pop()?;
                if end > j + 2 && b[a..z] != b[j + 2..end] {
                    return None;
                }
                let gt = end
                    + b[end..]
                        .iter()
                        .take_while(|c| c.is_ascii_whitespace())
                        .count();
                if b.get(gt) != Some(&b'>') {
                    return None;
                }
                j = gt + 1;
                done = true;
            } else if rest[0] == b'<' {
                let name = j + 1;
                let end = name + b[name..].iter().take_while(|&&c| name_byte(c)).count();
                if end == name {
                    return None;
                }
                let closed;
                (j, closed) = self.xml_tag(&mut from, end, reached)?;
                if closed {
                    done = true;
                } else {
                    if !self.end_tag_after(&b[name..end], j) {
                        return None;
                    }
                    open.push((name, end));
                }
            } else {
                // Text, up to the next `<`.
                let n = rest.iter().position(|&c| c == b'<')?;
                if open.is_empty() && !rest[..n].iter().all(u8::is_ascii_whitespace) {
                    return None;
                }
                j += n;
            }
            if done && open.is_empty() {
                self.regions.push((from, j, Kind::Markup));
                return Some(j);
            }
        }
    }

    /// The attributes of a tag from `j`: its end (after the `>`) and
    /// whether it closes itself.
    fn xml_tag(
        &mut self,
        from: &mut usize,
        mut j: usize,
        reached: &mut usize,
    ) -> Option<(usize, bool)> {
        let b = self.b;
        loop {
            *reached = j.min(b.len());
            match *b.get(j)? {
                b'>' => return Some((j + 1, false)),
                b'/' if b.get(j + 1) == Some(&b'>') => return Some((j + 2, true)),
                c if c.is_ascii_whitespace() || c == b'=' || name_byte(c) => j += 1,
                q @ (b'"' | b'\'') => {
                    let close = b[j + 1..].iter().position(|&c| c == q || c == b'<');
                    let end = j + 1 + close.unwrap_or(b.len() - j - 1);
                    if b.get(end) != Some(&q) {
                        *reached = end;
                        return None;
                    }
                    j = end + 1;
                }
                b'<' if b[j..].starts_with(b"<%=") => j = self.embedded(from, j, reached)?,
                _ => return None,
            }
        }
    }

    /// An embedded expression `<%= code %>` at `j`: emits the markup before
    /// it (from `from`) and its tokens; returns its end.
    fn embedded(&mut self, from: &mut usize, j: usize, reached: &mut usize) -> Option<usize> {
        self.regions.push((*from, j, Kind::Markup));
        self.push(j, j + 3, TokenClass::Punctuation);
        let end = self.nested(true, |lx| {
            let b = lx.b;
            let mut k = j + 3;
            // `<%=` ends in `=`: an operand follows.
            lx.last = Some((j + 2, j + 3));
            while k < b.len() {
                *reached = k;
                if b[k] == b'%' && b.get(k + 1) == Some(&b'>') {
                    lx.push(k, k + 2, TokenClass::Punctuation);
                    return Some(k + 2);
                }
                k = lx.step(k);
            }
            *reached = b.len();
            None
        })?;
        *from = end;
        Some(end)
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
/// character boundaries, in order): a token region is one token of its
/// class, a markup region is tokenized with the markup dialect.
fn assemble(src: &str, regions: &[(usize, usize, Kind)]) -> Vec<TokenDecl> {
    let mut out = Vec::new();
    let mut pos = Pos {
        src,
        i: 0,
        line: 1,
        col: 1,
    };
    let slice = |out: &mut Vec<TokenDecl>, pos: &mut Pos, a: usize, b: usize, opts| {
        pos.advance(a);
        let (bl, bc) = (pos.line, pos.col);
        for mut t in tokenize_with(src.get(a..b).unwrap_or_default(), opts) {
            shift(&mut t.span, a as u32, bl, bc);
            out.push(t);
        }
    };
    let mut gap_start = 0;
    let tail = (src.len(), src.len(), Kind::Markup);
    for &(a, b, kind) in regions.iter().chain(std::iter::once(&tail)) {
        if gap_start < a {
            slice(&mut out, &mut pos, gap_start, a, VB_TOKENIZER);
        }
        match kind {
            Kind::Markup if a < b => slice(&mut out, &mut pos, a, b, TokenizerOptions::HTML),
            Kind::Token(class) if a < b => {
                pos.advance(a);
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
            _ => {}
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
