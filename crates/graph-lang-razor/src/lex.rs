//! Splits a Razor file into markup and what is not markup: transitions
//! (`@`), C# code, strings and comments in it, Razor comments, directives.
//!
//! The lexer walks markup and code by turns, as the Razor parser does.
//! Markup becomes code at an `@`: an expression (`@Model.Name`, `@(...)`),
//! a block (`@{ }`, `@if (...) { } else { }`), a directive. Code becomes
//! markup at a `<` that starts a statement, at `@<` and at `@:`; the markup
//! runs to the end tag that matches its first tag (or to the end of the
//! line, for `@:`).
//!
//! Anything that does not close (`@{` without its `}`, a tag in code without
//! its end tag) is undone: the `@` is then text, or the markup ends with the
//! line, and scanning goes on right after. So one bad region costs only
//! itself. Failed attempts draw on a budget proportional to the input and
//! nesting is bounded, which keeps lexing linear.
use graph_core::TokenClass;

/// Nesting of code in markup in code past which an `@` or `<` is not
/// followed.
pub(crate) const MAX_NESTING: usize = 32;

/// Nesting of strings in interpolation holes past which a hole is text.
const MAX_HOLES: usize = 16;

/// Most `$` of a raw string that are read.
const MAX_DOLLARS: usize = 16;

/// Bytes a character literal may take.
const MAX_CHAR: usize = 14;

/// Brackets open at an `#if`, and `#if`s open, that its `#else` still goes
/// back to.
const MAX_IF: usize = 64;

/// The position reached, on success and on failure.
type Reached = Result<usize, usize>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Kind {
    /// C# code, to be tokenized.
    Code,
    /// One token.
    One(TokenClass),
}

/// A piece that is not markup, on character boundaries.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seg {
    pub start: usize,
    pub end: usize,
    pub kind: Kind,
    /// The `@code` or `@functions` block it is directly in, from 1.
    pub block: u32,
}

/// What a region of the file declares.
#[derive(Clone, Debug)]
pub(crate) enum Decl {
    /// A directive line: its word, its extent and where its text starts
    /// (with the comments in it).
    Line {
        word: &'static str,
        start: usize,
        text: usize,
        end: usize,
    },
    Section {
        name: String,
        start: usize,
        end: usize,
    },
}

#[derive(Default)]
pub(crate) struct Lexed {
    /// In order, disjoint.
    pub segs: Vec<Seg>,
    /// Markup whose elements nest among themselves only: the bodies of
    /// sections, the markup in the members of `@code`. In order of start,
    /// nested or disjoint.
    pub areas: Vec<(usize, usize)>,
    pub decls: Vec<Decl>,
    /// How many `@code` and `@functions` blocks there are.
    pub blocks: u32,
}

pub(crate) fn lex(src: &str) -> Lexed {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        out: Lexed::default(),
        block: 0,
        depth: 0,
        budget: 4 * src.len() + 65_536,
        no_razor_comment: usize::MAX,
        no_block_comment: usize::MAX,
        no_html_comment: usize::MAX,
    };
    // Nothing stops it before the end of the file.
    let _ = lx.markup(0, Stop::Eof);
    lx.out
}

/// Where markup ends.
#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Eof,
    /// At the `}` that closes a section.
    Brace,
    /// After the element that starts there.
    Element,
    /// At the end of the line.
    Line,
}

/// Where an `@` is.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Text,
    Tag,
    Quote,
    Code,
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    out: Lexed,
    /// The block pieces of code are recorded for (0: none).
    block: u32,
    depth: usize,
    /// Bytes failed attempts may still read.
    budget: usize,
    /// From where on there is no `*@`, `*/` or `-->`.
    no_razor_comment: usize,
    no_block_comment: usize,
    no_html_comment: usize,
}

/// Elements that have no end tag.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Elements that hold text only.
const RAW: &[&str] = &["script", "style", "textarea", "title"];

/// Words after an `@` that start a statement.
const STATEMENTS: &[&str] = &[
    "if", "for", "foreach", "while", "do", "switch", "lock", "using", "try",
];

/// Directives that take the rest of their line.
const LINES: &[&str] = &[
    "addTagHelper",
    "attribute",
    "implements",
    "inherits",
    "inject",
    "layout",
    "model",
    "namespace",
    "page",
    "preservewhitespace",
    "removeTagHelper",
    "rendermode",
    "tagHelperPrefix",
    "typeparam",
    "using",
];

fn find(b: &[u8], from: usize, what: &[u8]) -> Option<usize> {
    let p = b.get(from..)?.windows(what.len()).position(|w| w == what)?;
    Some(from + p)
}

/// Whitespace, or a byte order mark: no part of any token.
pub(crate) fn is_blank(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn is_name_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'.') || c >= 0x80
}

/// Whether the tag `name` is that of a component: a capital, and not all of
/// it capitals (`<Title>`, but not `<TITLE>`).
pub(crate) fn is_component(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.contains(|c: char| c.is_ascii_lowercase())
}

/// Whether two tags have the same name.
fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) && is_component(a) == is_component(b)
}

/// Whether `name` is that of one of the HTML elements `names`.
fn is_one_of(name: &str, names: &[&str]) -> bool {
    names.iter().any(|n| same_name(n, name))
}

impl<'a> Lexer<'a> {
    fn at(&self, i: usize) -> u8 {
        self.b.get(i).copied().unwrap_or(0)
    }

    fn push(&mut self, start: usize, end: usize, kind: Kind) {
        if start < end {
            self.out.segs.push(Seg {
                start,
                end,
                kind,
                block: self.block,
            });
        }
    }

    /// C# with no markup in it, in the same pieces as in a block. Its strings
    /// and comments end with it.
    fn line(&mut self, start: usize, end: usize) {
        let (src, b, no_block_comment) = (self.src, self.b, self.no_block_comment);
        (self.src, self.b) = (&src[..end], &b[..end]);
        self.no_block_comment = usize::MAX;
        let (mut gap, mut i) = (start, start);
        while i < end {
            match self.literal(i) {
                Some((to, class)) => {
                    self.push(gap, i, Kind::Code);
                    self.one(i, to, class);
                    (gap, i) = (to, to);
                }
                None => i += 1,
            }
        }
        self.push(gap, end, Kind::Code);
        (self.src, self.b, self.no_block_comment) = (src, b, no_block_comment);
    }

    fn one(&mut self, start: usize, end: usize, class: TokenClass) {
        self.push(start, end, Kind::One(class));
    }

    /// Runs `f` from `start`, undoing what it recorded when it fails.
    fn attempt(&mut self, start: usize, f: impl FnOnce(&mut Self) -> Reached) -> Reached {
        if self.budget == 0 || self.depth >= MAX_NESTING {
            return Err(start);
        }
        let before = (
            self.out.segs.len(),
            self.out.areas.len(),
            self.out.decls.len(),
            self.out.blocks,
            self.block,
        );
        self.depth += 1;
        let r = f(self);
        self.depth -= 1;
        if let Err(reached) = r {
            self.budget = self
                .budget
                .saturating_sub(reached.saturating_sub(start) + 1);
            self.out.segs.truncate(before.0);
            self.out.areas.truncate(before.1);
            self.out.decls.truncate(before.2);
            self.out.blocks = before.3;
            self.block = before.4;
        }
        r
    }

    fn skip_space(&self, i: usize) -> usize {
        self.src.get(i..).map_or(i, |s| {
            i + s.len() - s.trim_start_matches(char::is_whitespace).len()
        })
    }

    /// The end of the identifier at `i` (`i` when there is none).
    fn ident(&self, i: usize) -> usize {
        let Some(s) = self.src.get(i..) else { return i };
        if s.starts_with(|c: char| c.is_numeric()) {
            return i;
        }
        i + s
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(s.len())
    }

    fn word(&self, i: usize) -> &'a str {
        self.src.get(i..self.ident(i)).unwrap_or_default()
    }

    fn line_end(&self, i: usize) -> usize {
        self.b[i..]
            .iter()
            .position(|&c| c == b'\n' || c == b'\r')
            .map_or(self.b.len(), |p| i + p)
    }

    /// Whether only blanks stand before `i` on its line.
    fn starts_line(&self, i: usize) -> bool {
        self.b[..i]
            .iter()
            .rev()
            .find(|c| !matches!(c, b' ' | b'\t' | 0xEF | 0xBB | 0xBF))
            .is_none_or(|&c| c == b'\n' || c == b'\r')
    }

    // ---- Markup ----

    /// Markup from `i` to `stop`.
    fn markup(&mut self, mut i: usize, stop: Stop) -> Reached {
        let n = self.b.len();
        let mut braces = 0usize;
        // Elements open in an `Element`, by name, and the text element.
        let mut open: Vec<&'a str> = Vec::new();
        let mut raw: Option<&'a str> = None;
        while i < n {
            match self.b[i] {
                b'@' => {
                    i = self.transition(i, Place::Text);
                    continue;
                }
                b'\n' | b'\r' if stop == Stop::Line => return Ok(i),
                b'{' if stop == Stop::Brace => braces += 1,
                b'}' if stop == Stop::Brace => {
                    if braces == 0 {
                        return Ok(i);
                    }
                    braces -= 1;
                }
                b'<' if stop != Stop::Line => {
                    let closing = self.at(i + 1) == b'/';
                    let name = self.tag_name(i + 1 + usize::from(closing));
                    if let Some(r) = raw {
                        if !closing || !same_name(name, r) {
                            i += 1;
                            continue;
                        }
                        raw = None;
                    }
                    if self.b[i..].starts_with(b"<!--") && i < self.no_html_comment {
                        if let Some(end) = find(self.b, i + 4, b"-->") {
                            i = end + 3;
                            if stop == Stop::Element && open.is_empty() {
                                return Ok(i);
                            }
                            continue;
                        }
                        self.no_html_comment = i;
                    }
                    let end = if name.is_empty() {
                        Err(i)
                    } else {
                        self.attempt(i, |s| s.tag(i, name))
                    };
                    let Ok(end) = end else {
                        if stop == Stop::Element && open.is_empty() {
                            return Err(i);
                        }
                        i += 1;
                        continue;
                    };
                    let empty = self.b[end - 2] == b'/' || is_one_of(name, VOID);
                    if !closing && !empty && is_one_of(name, RAW) {
                        raw = Some(name);
                    }
                    i = end;
                    if stop != Stop::Element {
                        continue;
                    }
                    if closing {
                        // A void element is never open: tested first, since
                        // a search that finds nothing costs the whole stack
                        // (any other name then ends this attempt).
                        if !is_one_of(name, VOID) {
                            match open.iter().rposition(|o| same_name(o, name)) {
                                Some(p) => open.truncate(p),
                                None => return Err(i),
                            }
                        }
                    } else if !empty {
                        open.push(name);
                    }
                    if open.is_empty() {
                        return Ok(i);
                    }
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        match stop {
            Stop::Eof | Stop::Line => Ok(n),
            Stop::Brace | Stop::Element => Err(n),
        }
    }

    /// The tag name at `i`, empty when none starts there.
    fn tag_name(&self, i: usize) -> &'a str {
        if !(self.at(i).is_ascii_alphabetic() || self.at(i) >= 0x80) {
            return "";
        }
        let len = self.b[i..]
            .iter()
            .position(|&c| !is_name_byte(c))
            .unwrap_or(self.b.len() - i);
        self.src.get(i..i + len).unwrap_or_default()
    }

    /// The tag `name` whose `<` is at `i`, through its `>`.
    fn tag(&mut self, i: usize, name: &str) -> Reached {
        let n = self.b.len();
        let mut j = i + 1 + usize::from(self.at(i + 1) == b'/') + name.len();
        while j < n {
            match self.b[j] {
                b'>' => return Ok(j + 1),
                b'<' => return Err(j),
                q @ (b'"' | b'\'') => j = self.quoted(j, q)?,
                b'@' => j = self.transition(j, Place::Tag),
                _ => j += 1,
            }
        }
        Err(n)
    }

    /// The attribute value whose quote `q` is at `i`.
    fn quoted(&mut self, i: usize, q: u8) -> Reached {
        let n = self.b.len();
        let mut j = i + 1;
        while j < n {
            match self.b[j] {
                c if c == q => return Ok(j + 1),
                b'@' => j = self.transition(j, Place::Quote),
                _ => j += 1,
            }
        }
        Err(n)
    }

    /// The attribute `@onclick="..."`, `@bind-Value:event="..."` or
    /// `@onclick:preventDefault` at `i`: markup, but for the value, which is
    /// C# unless it has an `@` itself.
    fn directive_attribute(&mut self, i: usize) -> Option<usize> {
        let end = i + 1 + self.tag_name(i + 1).trim_end_matches('.').len();
        let mut j = self.skip_space(end);
        if self.at(j) != b'=' || self.at(j + 1) == b'=' {
            let modifier = self.b[i..end].contains(&b':');
            return modifier.then_some(end);
        }
        j = self.skip_space(j + 1);
        let q = self.at(j);
        if q != b'"' && q != b'\'' {
            return Some(end);
        }
        let stop = |&c: &u8| c == q || c == b'@';
        let close = j + 1 + self.b[j + 1..].iter().position(stop)?;
        if self.b[close] != q {
            return Some(j);
        }
        self.line(j + 1, close);
        Some(close + 1)
    }

    // ---- Transitions ----

    /// The `@` at `i`; returns where to go on, past it at least.
    fn transition(&mut self, i: usize, place: Place) -> usize {
        match self.at(i + 1) {
            b'@' => return i + 2,
            b'*' => return self.razor_comment(i).unwrap_or(i + 1),
            b'(' | b'{' => {
                let r = self.attempt(i, |s| {
                    s.one(i, i + 1, TokenClass::Punctuation);
                    s.group(i + 1)
                });
                return r.unwrap_or(i + 1);
            }
            _ => {}
        }
        let word = self.word(i + 1);
        let mail = self.src[..i]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if word.is_empty() || mail {
            return i + 1;
        }
        if place == Place::Tag {
            if let Some(end) = self.directive_attribute(i) {
                return end;
            }
        }
        let after = i + 1 + word.len();
        // `@if (x) { @section Menu { ... } }`
        let nested = place == Place::Code && word == "section" && self.block == 0;
        if place == Place::Text || nested {
            if let Some(end) = self.directive(i, word, after, nested) {
                return end;
            }
        }
        let next = self.skip_space(after);
        let statement = STATEMENTS.contains(&word)
            || word == "await" && self.word(next) == "foreach" && next > after;
        if statement {
            let r = self.attempt(i, |s| {
                s.one(i, i + 1, TokenClass::Punctuation);
                s.statement(i + 1)
            });
            if let Ok(end) = r {
                return end;
            }
        }
        self.expression(i)
    }

    /// `@* ... *@` at `i`.
    fn razor_comment(&mut self, i: usize) -> Option<usize> {
        if i >= self.no_razor_comment {
            return None;
        }
        let Some(p) = find(self.b, i + 2, b"*@") else {
            self.no_razor_comment = i;
            return None;
        };
        self.one(i, p + 2, TokenClass::Comment);
        Some(p + 2)
    }

    /// The directive `word` at `i`, whose text starts at or after `after`.
    /// One in code (`nested`) is a section that closes, or none.
    fn directive(&mut self, i: usize, word: &str, after: usize, nested: bool) -> Option<usize> {
        let j = self.skip_space(after);
        match word {
            "code" | "functions" if self.at(j) == b'{' => {
                let r = self.attempt(i, |s| {
                    s.one(i, i + 1, TokenClass::Punctuation);
                    s.one(i + 1, after, TokenClass::Keyword);
                    s.out.blocks += 1;
                    let outer = std::mem::replace(&mut s.block, s.out.blocks);
                    let end = s.group(j)?;
                    s.block = outer;
                    Ok(end)
                });
                return r.ok();
            }
            "section" if j > after => {
                let name = self.word(j);
                let open = self.skip_space(j + name.len());
                if name.is_empty() || self.at(open) != b'{' {
                    return None;
                }
                let head = |s: &mut Self| {
                    s.one(i, i + 1, TokenClass::Punctuation);
                    s.one(i + 1, after, TokenClass::Keyword);
                    s.push(j, j + name.len(), Kind::Code);
                    s.one(open, open + 1, TokenClass::Punctuation);
                };
                let r = self.attempt(i, |s| {
                    head(s);
                    let area = s.out.areas.len();
                    s.out.areas.push((open + 1, open + 1));
                    let decl = s.out.decls.len();
                    let section = |end| Decl::Section {
                        name: name.to_string(),
                        start: i,
                        end,
                    };
                    s.out.decls.push(section(open + 1));
                    let close = s.markup(open + 1, Stop::Brace)?;
                    s.out.areas[area].1 = close;
                    s.out.decls[decl] = section(close + 1);
                    s.one(close, close + 1, TokenClass::Punctuation);
                    Ok(close + 1)
                });
                if nested {
                    return r.ok();
                }
                return Some(r.unwrap_or_else(|_| {
                    // Its `}` is missing: the body is markup of the page.
                    head(self);
                    self.out.decls.push(Decl::Section {
                        name: name.to_string(),
                        start: i,
                        end: open + 1,
                    });
                    open + 1
                }));
            }
            _ => {}
        }
        let known = LINES.iter().find(|&&w| w == word)?;
        if self.depth > 0 || !self.starts_line(i) {
            return None;
        }
        let blank = matches!(self.at(after), b' ' | b'\t');
        let line = self.line_end(after);
        let mut end = find(&self.b[..line], after, b"@*").unwrap_or(line);
        let text = self.src.get(after..end).unwrap_or_default();
        end = after + text.trim_end_matches(is_blank).len();
        let text = end - text.trim_matches(is_blank).len();
        let ok = match *known {
            "using" => blank && self.at(text) != b'(' && text < end,
            "page" => {
                let rest = &self.b[text..end];
                [&b"\""[..], b"@", b"//", b"/*"]
                    .iter()
                    .any(|p| rest.starts_with(p))
                    || text == end
            }
            "attribute" => self.at(text) == b'[',
            "addTagHelper" | "removeTagHelper" | "tagHelperPrefix" => blank,
            // `@model is a word` in text: the directive has a type.
            _ => blank && text < end && self.at(text) != b'<',
        };
        if !ok {
            return None;
        }
        self.one(i, i + 1, TokenClass::Punctuation);
        self.one(i + 1, after, TokenClass::Keyword);
        self.line(text, end);
        self.out.decls.push(Decl::Line {
            word: known,
            start: i,
            text,
            end,
        });
        Some(end)
    }

    /// `@Name.Of(x)[1]?.Thing` at `i`.
    fn expression(&mut self, i: usize) -> usize {
        self.one(i, i + 1, TokenClass::Punctuation);
        let mut gap = i + 1;
        let mut end = self.ident(gap);
        if self.word(gap) == "await" {
            let operand = self.skip_space(end);
            if self.at(end) == b' ' && self.ident(operand) > operand {
                end = self.ident(operand);
            }
        }
        loop {
            let next = match (self.at(end), self.at(end + 1)) {
                (b'(' | b'[', _) => end,
                (b'!', b'(' | b'[' | b'.') | (b'?', b'[') => end + 1,
                (b'?', b'.') if self.ident(end + 2) > end + 2 => end + 1,
                (b'.', _) if self.ident(end + 1) > end + 1 => end,
                (b':', b':') if self.ident(end + 2) > end + 2 => end + 1,
                _ => break,
            };
            if matches!(self.at(next), b'(' | b'[') {
                let r = self.attempt(next, |s| {
                    s.push(gap, next, Kind::Code);
                    s.group(next)
                });
                let Ok(close) = r else { break };
                (gap, end) = (close, close);
            } else {
                let name = self.ident(next + 1);
                if name == next + 1 {
                    break;
                }
                end = name;
            }
        }
        self.push(gap, end, Kind::Code);
        end
    }

    // ---- Code ----

    /// The statement whose keyword is at `i`, with what continues it
    /// (`else`, `catch`, `finally`, the `while` of a `do`).
    fn statement(&mut self, mut i: usize) -> Reached {
        let mut word = self.word(i);
        loop {
            // `gap` holds the words up to the next bracket.
            let gap = i;
            let mut j = self.skip_space(i + word.len());
            if word == "await" || word == "else" && self.word(j) == "if" {
                word = self.word(j);
                j = self.skip_space(j + word.len());
            }
            let mut from = gap;
            if self.at(j) == b'(' {
                self.push(from, j, Kind::Code);
                j = self.group(j)?;
                (from, j) = (j, self.skip_space(j));
                if word == "catch" && self.word(j) == "when" {
                    j = self.skip_space(j + 4);
                    self.push(from, j, Kind::Code);
                    j = self.group(j)?;
                    (from, j) = (j, self.skip_space(j));
                }
            } else if !matches!(word, "do" | "try" | "else" | "catch" | "finally") {
                return Err(j);
            }
            if self.at(j) != b'{' {
                return Err(j);
            }
            self.push(from, j, Kind::Code);
            let end = self.group(j)?;
            let next = self.skip_space(end);
            let then = self.word(next);
            match (word, then) {
                ("if", "else") | ("try" | "catch", "catch" | "finally") => {}
                ("do", "while") => {
                    let open = self.skip_space(next + 5);
                    self.push(next, open, Kind::Code);
                    let close = self.group(open)?;
                    if self.at(close) == b';' {
                        self.push(close, close + 1, Kind::Code);
                        return Ok(close + 1);
                    }
                    return Ok(close);
                }
                _ => return Ok(end),
            }
            (i, word) = (next, then);
        }
    }

    /// Code from the bracket at `i` through the one that closes it.
    fn group(&mut self, i: usize) -> Reached {
        let n = self.b.len();
        let closer = |c: u8| match c {
            b'(' => b')',
            b'[' => b']',
            _ => b'}',
        };
        if !matches!(self.at(i), b'(' | b'[' | b'{') {
            return Err(i);
        }
        let mut open = vec![closer(self.b[i])];
        // The brackets open at each `#if`: a later branch starts there.
        let mut at_if: Vec<Option<Vec<u8>>> = Vec::new();
        // Code up to `gap` is recorded; whether a statement can start here.
        let mut gap = i;
        let mut start = self.b[i] == b'{';
        let mut i = i + 1;
        while i < n {
            let c = self.b[i];
            let next = self.at(i + 1);
            let special = self.literal(i);
            if let Some((end, class)) = special {
                self.push(gap, i, Kind::Code);
                self.one(i, end, class);
                (gap, i) = (end, end);
                start &= class == TokenClass::Comment;
                continue;
            }
            match c {
                b'@' if next == b'*' => {
                    self.push(gap, i, Kind::Code);
                    gap = i;
                    match self.razor_comment(i) {
                        Some(end) => (gap, i) = (end, end),
                        None => i += 1,
                    }
                    continue;
                }
                b'@' if next == b'<' && !self.tag_name(i + 2).is_empty() => {
                    self.push(gap, i, Kind::Code);
                    self.one(i, i + 1, TokenClass::Punctuation);
                    i = self.fragment(i + 1, Stop::Element);
                    (gap, start) = (i, false);
                    continue;
                }
                b'@' if start && next == b':' => {
                    self.push(gap, i, Kind::Code);
                    self.one(i, i + 2, TokenClass::Punctuation);
                    i = self.fragment(i + 2, Stop::Line);
                    gap = i;
                    continue;
                }
                b'@' if start => {
                    let word = self.word(i + 1);
                    self.push(gap, i, Kind::Code);
                    let nested = next == b'(' || !word.is_empty() && !STATEMENTS.contains(&word);
                    if nested {
                        // An expression whose value is written out.
                        gap = i;
                        i = self.transition(i, Place::Code);
                        if self.out.segs.last().is_some_and(|s| s.end == i) {
                            gap = i;
                        }
                    } else {
                        self.one(i, i + 1, TokenClass::Punctuation);
                        (gap, i) = (i + 1, i + 1);
                    }
                    continue;
                }
                b'<' if start
                    && (matches!(next, b'/' | b'!') || !self.tag_name(i + 1).is_empty()) =>
                {
                    self.push(gap, i, Kind::Code);
                    i = self.fragment(i, Stop::Element);
                    gap = i;
                    continue;
                }
                b'(' | b'[' | b'{' => {
                    open.push(closer(c));
                    start = c == b'{';
                }
                b')' | b']' => {
                    if open.last() == Some(&c) {
                        open.pop();
                    }
                    start = false;
                }
                b'}' => {
                    while open.last().is_some_and(|&o| o != b'}') {
                        open.pop();
                    }
                    if open.pop().is_none() {
                        return Err(i);
                    }
                    start = true;
                }
                b';' | b':' => start = true,
                b'#' if self.starts_line(i) => {
                    match self.word(self.skip_space(i + 1)) {
                        "if" => {
                            let keep = open.len() <= MAX_IF && at_if.len() < MAX_IF;
                            at_if.push(keep.then(|| open.clone()));
                        }
                        "else" | "elif" => {
                            if let Some(Some(o)) = at_if.last() {
                                open.clone_from(o);
                            }
                        }
                        "endif" => {
                            at_if.pop();
                        }
                        _ => {}
                    }
                    start = false;
                }
                c if c.is_ascii_whitespace() => {}
                _ => start = false,
            }
            i += 1;
            if open.is_empty() {
                self.push(gap, i, Kind::Code);
                return Ok(i);
            }
        }
        Err(n)
    }

    /// Markup in code at `i`: an element, or without its end tag the rest of
    /// the line; or (`stop` is `Line`) a line. Returns its end.
    fn fragment(&mut self, i: usize, stop: Stop) -> usize {
        let block = std::mem::replace(&mut self.block, 0);
        let area = self.out.areas.len();
        if block > 0 {
            self.out.areas.push((i, i));
        }
        let mut end = Err(i);
        if stop == Stop::Element {
            end = self.attempt(i, |s| s.markup(i, Stop::Element));
        }
        let end = end
            .or_else(|_| self.markup(i, Stop::Line))
            .unwrap_or(self.b.len());
        if block > 0 {
            self.out.areas[area].1 = end;
        }
        self.block = block;
        end
    }

    /// The string, character, comment or lone quote of C# at `i`: its end.
    fn literal(&mut self, i: usize) -> Option<(usize, TokenClass)> {
        let (c, next) = (self.b[i], self.at(i + 1));
        match c {
            b'"' | b'$' | b'@' => match self.string(i, 0) {
                Some(end) => Some((end, TokenClass::Literal)),
                None if c == b'"' => Some((i + 1, TokenClass::Punctuation)),
                None => None,
            },
            b'\'' => Some(match self.character(i) {
                Some(end) => (end, TokenClass::Literal),
                None => (i + 1, TokenClass::Punctuation),
            }),
            b'`' => Some((i + 1, TokenClass::Punctuation)),
            b'/' if next == b'/' => {
                let line = self.src.get(i..self.line_end(i)).unwrap_or_default();
                Some((i + line.trim_end().len(), TokenClass::Comment))
            }
            b'/' if next == b'*' => {
                let close = (i < self.no_block_comment)
                    .then(|| find(self.b, i + 2, b"*/"))
                    .flatten();
                Some(match close {
                    Some(p) => (p + 2, TokenClass::Comment),
                    None => {
                        self.no_block_comment = self.no_block_comment.min(i);
                        (i + 1, TokenClass::Punctuation)
                    }
                })
            }
            _ => None,
        }
    }

    /// End of the character literal at `i`: not empty, on one line.
    fn character(&self, i: usize) -> Option<usize> {
        let stop = self.b.len().min(i + MAX_CHAR);
        let mut j = i + 1;
        while j < stop {
            match self.b[j] {
                b'\\' => j += 2,
                b'\'' => return (j > i + 1).then_some(j + 1),
                b'\n' | b'\r' => return None,
                _ => j += 1,
            }
        }
        None
    }

    /// End of the string at `i`, whose `$` and `@` start there, if any.
    fn string(&mut self, i: usize, holes: usize) -> Option<usize> {
        let mut q = i;
        while matches!(self.at(q), b'$' | b'@') && q - i < MAX_DOLLARS {
            q += 1;
        }
        if self.at(q) != b'"' {
            return None;
        }
        if self.budget == 0 {
            return None;
        }
        let dollars = self.b[i..q].iter().filter(|&&c| c == b'$').count();
        if q - i > dollars + 1 || dollars > 1 && dollars < q - i {
            return None;
        }
        let verbatim = q - i > dollars;
        let run = self.b[q..].iter().take_while(|&&c| c == b'"').count();
        let r = if run >= 3 && !verbatim {
            self.raw_string(q, run)
        } else if dollars > 1 {
            return None;
        } else {
            self.quoted_string(q, verbatim, dollars == 1, holes)
        };
        if let Err(reached) = r {
            self.budget = self.budget.saturating_sub(reached - i + 1);
        }
        r.ok()
    }

    /// `"""` ... `"""`: as many quotes, or more, close it.
    fn raw_string(&self, q: usize, run: usize) -> Reached {
        let mut j = q + run;
        while j < self.b.len() {
            if self.b[j] != b'"' {
                j += 1;
                continue;
            }
            let close = self.b[j..].iter().take_while(|&&c| c == b'"').count();
            j += close;
            if close >= run {
                return Ok(j);
            }
        }
        Err(j)
    }

    fn quoted_string(&mut self, q: usize, verbatim: bool, holed: bool, holes: usize) -> Reached {
        let mut j = q + 1;
        // A `{` whose hole does not close is text, and so are the later ones.
        let mut holed = holed;
        while j < self.b.len() {
            match self.b[j] {
                b'"' if verbatim && self.at(j + 1) == b'"' => j += 2,
                b'"' => return Ok(j + 1),
                b'\\' if !verbatim => j += 2,
                b'\n' | b'\r' if !verbatim => return Err(j),
                b'{' if holed && self.at(j + 1) == b'{' => j += 2,
                b'{' if holed => match self.hole(j, verbatim, holes + 1) {
                    Ok(end) => j = end,
                    Err(reached) => {
                        self.budget = self.budget.saturating_sub(reached - j + 1);
                        holed = false;
                        j += 1;
                    }
                },
                _ => j += 1,
            }
        }
        Err(self.b.len())
    }

    /// The interpolation hole whose `{` is at `i`.
    fn hole(&mut self, i: usize, verbatim: bool, holes: usize) -> Reached {
        if holes > MAX_HOLES || self.budget == 0 {
            return Err(i);
        }
        let mut depth = 0usize;
        let mut j = i;
        while j < self.b.len() {
            match self.b[j] {
                b'{' | b'(' | b'[' => depth += 1,
                b'}' | b')' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(j + 1);
                    }
                }
                b'\n' | b'\r' if !verbatim => return Err(j),
                b'\'' => {
                    j = self.character(j).unwrap_or(j + 1);
                    continue;
                }
                b'"' | b'$' | b'@' => {
                    if let Some(end) = self.string(j, holes) {
                        j = end;
                        continue;
                    }
                    if self.b[j] == b'"' {
                        return Err(j);
                    }
                }
                _ => {}
            }
            j += 1;
        }
        Err(j)
    }
}
