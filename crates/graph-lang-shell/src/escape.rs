//! What is quoted, escaped or a here-document (#471, #473).
//!
//! The shared tokenizer knows the simple forms only: it reads the `"` of `\"`
//! as the start of a string, ends `"${x//"'"}"` at its second quote and takes
//! `<<End-Of-Usage` for `<<End`. [`mask`] walks the source with the shell's own
//! rules and overwrites what the tokenizer would misread with other
//! characters of the same width; the masked source is tokenized and scanned,
//! and [`unmask`] puts the real text back, so spans and texts are exact.
//!
//! | where | what a backslash does |
//! |---|---|
//! | outside quotes, `case` patterns, `[[ ... ]]` | escapes the next character |
//! | `"..."`, `` `...` ``, `$'...'`, `${...}` | escapes, inside the one token |
//! | `'...'`, heredoc bodies | nothing |
//! | before a line break | joins the lines: the only `\` left unmasked |
//!
//! A string runs to its own closing quote, over the `$(...)` and `${...}` in
//! it with their quotes, comments, heredocs and `case` patterns. When one of
//! them never closes, the plain rule takes over: up to the next `"`.
//!
//! To know where it is, the walk skips comments, `$` words and the rest
//! exactly as the tokenizer's `shell_words` dialect lexes the masked source;
//! a test checks that the two agree.
use crate::grammar::{Close, Grammar};
use graph_core::TokenDecl;
use std::collections::HashMap;

/// Stands for the `$` of a `${ command; }` on more lines, for the scanner.
pub(crate) const COMMANDS: u8 = 1;

/// A source as the tokenizer reads it.
pub(crate) struct Masked {
    /// As long as the source, with the same line breaks.
    pub(crate) text: String,
    /// Offsets of the escaped blanks, in order: `a\ b` is one word.
    pub(crate) blanks: Vec<usize>,
}

/// `src` with everything masked that the tokenizer would misread, or `None`
/// when there is nothing.
pub(crate) fn mask(src: &str) -> Option<Masked> {
    let mut w = Walk::new(src);
    w.run();
    w.masked()
}

pub(crate) struct Walk<'a> {
    src: &'a str,
    b: &'a [u8],
    i: usize,
    /// What to write where.
    masks: Vec<(usize, u8)>,
    /// See [`Masked::blanks`].
    blanks: Vec<usize>,
    braces: Braces,
    /// Heredocs whose bodies start at the next line.
    heredocs: Vec<Heredoc<'a>>,
    /// Their line goes on after a `\`, so the bodies start further down.
    continued: bool,
    /// Where each line's text is last found, for `<<` and for `<<-`; made when
    /// first asked for.
    lines: [Option<HashMap<&'a str, usize>>; 2],
    /// Open parentheses: whether each is arithmetic, where `<<` shifts.
    parens: Vec<bool>,
    /// A string with a `$(...)` or `${...}` ran to the end of the input
    /// unclosed: no more attempts, which keeps the walk linear.
    strings_off: bool,
    /// The same for a `${...}` outside strings.
    parameters_off: bool,
    /// The same for a heredoc's body that could not be made a string.
    bodies_off: bool,
    /// The strings, comments, `${...}` and heredoc bodies it saw.
    #[cfg(test)]
    pub(crate) seen: Vec<(usize, usize)>,
}

impl<'a> Walk<'a> {
    pub(crate) fn new(src: &'a str) -> Self {
        Self {
            src,
            b: src.as_bytes(),
            i: 0,
            masks: Vec::new(),
            blanks: Vec::new(),
            braces: Braces::default(),
            heredocs: Vec::new(),
            continued: false,
            lines: [None, None],
            parens: Vec::new(),
            strings_off: false,
            parameters_off: false,
            bodies_off: false,
            #[cfg(test)]
            seen: Vec::new(),
        }
    }

    /// The source with the masks applied, if there are any.
    pub(crate) fn masked(self) -> Option<Masked> {
        if self.masks.is_empty() {
            return None;
        }
        let mut out = self.b.to_vec();
        for (p, c) in self.masks {
            out[p] = c;
        }
        let text = String::from_utf8(out).ok()?;
        Some(Masked {
            text,
            blanks: self.blanks,
        })
    }

    pub(crate) fn run(&mut self) {
        while self.i < self.b.len() {
            let i = self.i;
            let next = self.b.get(i + 1).copied();
            #[cfg(test)]
            let (masks, comment) = (self.masks.len(), self.b[i] == b'#' && self.comment_at(i));
            self.i = match self.b[i] {
                b'\\' => self.escape(i),
                b'\n' => {
                    self.i = i + 1;
                    self.heredoc_bodies();
                    self.i
                }
                b'#' if self.comment_at(i) => {
                    let arithmetic = self.parens.last() == Some(&true);
                    if glob_flags(self.b, i) || arithmetic && character_code(self.b, i) {
                        self.hide(i);
                        i + 1
                    } else {
                        self.line_end(i)
                    }
                }
                b'$' => match next {
                    Some(b'\'') => quoted_end(self.b, i + 1),
                    Some(b'{') => self.parameter(i),
                    // `$#`, `$$`: one word, not a comment or another `$`.
                    Some(b'#' | b'$') => i + 2,
                    _ => i + 1,
                },
                b'\'' => match find(self.b, i + 1, b'\'') {
                    Some(p) => p + 1,
                    None => self.line_end(i),
                },
                b'"' => self.double_quoted(i),
                b'`' => quoted_end(self.b, i),
                b'<' if i == 0 || self.b[i - 1] != b'<' || self.hidden(i - 1) => {
                    self.heredoc_marker(i).unwrap_or(i + 1)
                }
                b'(' => {
                    let arithmetic = next == Some(b'(') || self.parens.last() == Some(&true);
                    self.parens.push(arithmetic);
                    i + 1
                }
                b')' => {
                    self.parens.pop();
                    i + 1
                }
                _ => i + 1,
            };
            #[cfg(test)]
            match self.b[i] {
                // The tokenizer's comments hold the `\r` before a line break.
                b'#' if comment && self.masks.len() == masks => self.seen.push((i, eol(self.b, i))),
                b'\'' | b'"' | b'`' => self.seen.push((i, self.i)),
                b'$' if self.i > i + 1 => self.seen.push((i, self.i)),
                _ => {}
            }
        }
        if self.continued {
            // No body follows; the tokenizer would take one after the `\`.
            self.heredoc_bodies();
        }
    }

    /// Masks the (ASCII) character at `p` with one that means nothing, of the
    /// same class in the tokenizer.
    fn hide(&mut self, p: usize) {
        let c = if b"+-*/%=<>!&|^~?@".contains(&self.b[p]) {
            b'%'
        } else {
            b','
        };
        self.masks.push((p, c));
    }

    /// Whether the last mask is at `p`.
    fn hidden(&self, p: usize) -> bool {
        self.masks.last().is_some_and(|m| m.0 == p)
    }

    /// The `\` at `i`; returns where to go on.
    fn escape(&mut self, i: usize) -> usize {
        match self.b.get(i + 1) {
            // A line continuation stays as it is.
            None => i + 1,
            Some(b'\n') => self.continuation(i + 1),
            Some(b'\r') if self.b.get(i + 2) == Some(&b'\n') => self.continuation(i + 2),
            Some(&c) => {
                self.hide(i);
                if c.is_ascii_punctuation() && c != b'_' {
                    self.hide(i + 1);
                    if c == b'$' && self.lone_brace(i + 2) {
                        self.hide(i + 2);
                        return i + 3;
                    }
                    return i + 2;
                }
                // Nothing to hide: a letter or a blank opens nothing.
                if matches!(c, b' ' | b'\t') {
                    self.blanks.push(i + 1);
                }
                if c.is_ascii_whitespace() && self.b.get(i + 2) == Some(&b'#') {
                    // `\ #` is one word, not the start of a comment.
                    self.hide(i + 2);
                    return i + 3;
                }
                i + 1
            }
        }
    }

    /// The line break at `i` after a `\`.
    fn continuation(&mut self, i: usize) -> usize {
        self.continued |= !self.heredocs.is_empty();
        i + 1
    }

    /// Whether a `{` at `i`, after `\$`, is one that its word does not close:
    /// a character like any other, not the start of a group.
    fn lone_brace(&self, i: usize) -> bool {
        self.b.get(i) == Some(&b'{')
            && self.b[i + 1..]
                .iter()
                .find(|&&c| c == b'}' || c.is_ascii_whitespace() || b"\\\"'`;&|()<>{".contains(&c))
                != Some(&b'}')
    }

    /// Whether the `#` at `i` starts a comment: only at the start of a word.
    fn comment_at(&self, i: usize) -> bool {
        self.masks.last().is_none_or(|m| m.0 + 1 != i)
            && self.src[..i]
                .chars()
                .next_back()
                .is_none_or(|c| c.is_whitespace() || c == '\u{feff}' || ";&|()".contains(c))
    }

    /// The line break ending the line of `i` (or the end), before a `\r`.
    fn line_end(&self, i: usize) -> usize {
        let end = eol(self.b, i);
        if end > i + 1 && self.b[end - 1] == b'\r' {
            end - 1
        } else {
            end
        }
    }

    /// `${...}` at `i`: one token, whatever is in it.
    fn parameter(&mut self, i: usize) -> usize {
        if holds_commands(self.b, i) {
            let end = self.unclosed_parameter(i);
            if end == i + 1 {
                // On more lines, it is read as code.
                self.masks.push((i, COMMANDS));
            }
            return end;
        }
        if !self.parameters_off {
            if let Some(mut end) = self.nested_end(i) {
                let text = &self.b[i + 2..end - 1];
                if text.contains(&b'\n') {
                    // The tokenizer reads one on one line only.
                    self.literal(i, end);
                    return end;
                }
                // `${x:-{}}` ends at the first `}`. The other one is a part of
                // the word, and reads better with the brace it belongs to.
                let count = |c| text.iter().filter(|&&t| t == c).count();
                let mut open = count(b'{').saturating_sub(count(b'}'));
                while open > 0 && self.b.get(end) == Some(&b'}') {
                    (open, end) = (open - 1, end + 1);
                }
                for p in i + 2..end - 1 {
                    if matches!(self.b[p], b'{' | b'}') {
                        self.hide(p);
                    }
                }
                return end;
            }
            self.parameters_off = true;
        }
        self.unclosed_parameter(i)
    }

    /// `${...}` at `i` when quotes in it do not close: up to the brace that
    /// closes it on its line, whatever is quoted. An escaped brace in it does
    /// not count.
    fn unclosed_parameter(&mut self, i: usize) -> usize {
        if i >= self.braces.end {
            self.braces = Braces::of_line(self.b, i, eol(self.b, i));
        }
        let pairs = &self.braces.pairs;
        match pairs.binary_search_by_key(&(i + 1), |p| p.0) {
            Ok(k) => {
                let close = pairs[k].1;
                let e = &self.braces.escaped;
                let from = e.partition_point(|&p| p < i);
                let to = e.partition_point(|&p| p < close);
                self.masks.extend(e[from..to].iter().map(|&p| (p, b',')));
                close + 1
            }
            Err(_) => {
                // One `$` token either way, and the tokenizer neither looks
                // for the end again nor finds it at an escaped brace.
                self.hide(i);
                i + 1
            }
        }
    }

    /// Makes `from..to` one string for the tokenizer, whatever is in it. It
    /// ends with an ASCII character.
    fn literal(&mut self, from: usize, to: usize) {
        if to - from == 1 {
            // Too short for quotes: a number is of the same class.
            self.masks.push((from, b'0'));
            return;
        }
        for p in from + 1..to - 1 {
            if matches!(self.b[p], b'"' | b'\\' | b'$') {
                self.hide(p);
            }
        }
        // A longer character as so many: they do not end the token's last
        // line, so its columns stay right.
        let first = self.src[from..].chars().next().map_or(1, char::len_utf8);
        self.masks
            .extend((from + 1..from + first).map(|p| (p, b'x')));
        self.masks.push((from, b'"'));
        self.masks.push((to - 1, b'"'));
    }

    /// The `"` at `i`; returns where its string ends.
    fn double_quoted(&mut self, i: usize) -> usize {
        let plain = quoted_end(self.b, i);
        let end = if self.strings_off {
            None
        } else {
            self.nested_end(i)
        };
        self.strings_off |= end.is_none();
        let to = end.unwrap_or(plain);
        for p in i + 1..to {
            let c = self.b[p];
            // The tokenizer looks for a string's end itself at a `$(`.
            if c == b'$' && self.b.get(p + 1) == Some(&b'(')
                || to != plain && p + 1 < to && matches!(c, b'"' | b'\\')
            {
                self.hide(p);
            }
        }
        to
    }

    /// `<<WORD` at `i`: where the marker ends, or where to go on.
    fn heredoc_marker(&mut self, i: usize) -> Option<usize> {
        if self.parens.last() == Some(&true) {
            return None;
        }
        let after = self.src[i..].strip_prefix("<<")?;
        if after.starts_with('<') {
            return None;
        }
        let doc = Heredoc::at(self.src, i).filter(|d| {
            // `let a[1<<2]=3` holds no heredoc.
            d.style == Style::Plain || self.has_line(&d.delimiter, d.strip, i)
        });
        let Some(doc) = doc else {
            self.hide(i + 1);
            return Some(i + 2);
        };
        let end = doc.end;
        match doc.style {
            Style::Plain => {}
            Style::Masked => {
                self.mask_word(end - doc.delimiter.len(), &doc.delimiter);
            }
            Style::Body => {
                self.heredocs.push(doc);
                self.hide(i + 1);
                // The word is read as any other.
                return Some(i + 2);
            }
        }
        self.heredocs.push(doc);
        Some(end)
    }

    /// Masks the word of a [`Style::Masked`] heredoc at `p`.
    fn mask_word(&mut self, p: usize, word: &str) {
        let bytes = word.bytes().enumerate();
        self.masks
            .extend(bytes.map(|(k, c)| (p + k, word_byte(k, c))));
    }

    /// Whether a line after `i` is `text`.
    fn has_line(&mut self, text: &str, strip: bool, i: usize) -> bool {
        let (src, len) = (self.src, self.b.len());
        let lines = self.lines[usize::from(strip)].get_or_insert_with(|| {
            let mut lines = HashMap::new();
            let mut p = 0;
            while p < len {
                let end = eol(src.as_bytes(), p);
                lines.insert(heredoc_line(&src[p..end], strip).1, p);
                p = end + 1;
            }
            lines
        });
        lines.get(text).is_some_and(|&last| last > i)
    }

    /// Skips the bodies of the pending heredocs, which start at `self.i`.
    fn heredoc_bodies(&mut self) {
        let docs = std::mem::take(&mut self.heredocs);
        // The tokenizer knows of all of a line's heredocs or of none, or it
        // would look for the bodies in the wrong place.
        let continued = std::mem::take(&mut self.continued);
        let hidden = continued || docs.iter().any(|d| d.style == Style::Body);
        for doc in docs.iter().filter(|d| hidden && d.style != Style::Body) {
            self.hide(doc.at + 1);
            if doc.word.starts_with('\\') {
                self.hide(doc.end - doc.word.len());
            }
        }
        for doc in &docs {
            let start = self.i;
            if start >= self.b.len() || hidden && self.bodies_off {
                break;
            }
            // The word as the tokenizer reads it.
            let word = doc.delimiter.bytes().enumerate();
            let masked: String = word.map(|(k, c)| char::from(word_byte(k, c))).collect();
            let mut p = start;
            let mut end = self.b.len();
            while p < self.b.len() {
                let line_end = eol(self.b, p);
                let (tabs, line) = heredoc_line(&self.src[p..line_end], doc.strip);
                if line == doc.delimiter {
                    end = p + tabs + line.len();
                    if doc.style == Style::Masked {
                        self.mask_word(p + tabs, line);
                    }
                    break;
                }
                if doc.style == Style::Masked && line == masked {
                    self.hide(p + tabs);
                }
                p = line_end + 1;
            }
            if hidden {
                let body = self.src[start..end].trim_start_matches(is_gap);
                let from = end - body.len();
                let body = body.trim_end_matches(is_gap);
                let lines = body.contains('\n') || body.starts_with(|c: char| c.is_ascii());
                if lines && body.ends_with(|c: char| c.is_ascii()) {
                    self.literal(from, from + body.len());
                    #[cfg(test)]
                    self.seen.push((from, from + body.len()));
                } else if !body.is_empty() {
                    // Read as code, as the tokenizer will.
                    self.bodies_off = true;
                    break;
                }
            }
            #[cfg(test)]
            if !hidden && !self.src[start..end].trim_matches(is_gap).is_empty() {
                let body = self.src[start..end].trim_start_matches(is_gap);
                self.seen.push((end - body.len(), end));
            }
            self.i = end;
            // Past the terminator's line break, to the next body.
            let line_end = eol(self.b, end);
            if line_end == self.b.len() {
                break;
            }
            self.i = line_end + 1;
        }
    }

    /// The end of the `"..."` or `${...}` at `i`, by the shell's rules for all
    /// that it holds; `None` when anything in it never closes.
    fn nested_end(&self, i: usize) -> Option<usize> {
        let b = self.b;
        let mut open: Vec<Nested> = Vec::new();
        let mut p = i;
        loop {
            let c = *b.get(p)?;
            // What opens and closes the same way everywhere.
            if c == b'\\' {
                if let Some(Nested::Code(code)) = open.last_mut() {
                    if b.get(p + 1) != Some(&b'\n') {
                        code.word(None);
                    }
                }
                p += 2;
                continue;
            }
            let next = b.get(p + 1).copied();
            let quoted = matches!(
                open.last(),
                Some(Nested::Quote | Nested::Parameter { quoted: true, .. })
            );
            if matches!(c, b'"' | b'\'' | b'`' | b'$') {
                if let Some(Nested::Code(code)) = open.last_mut() {
                    code.word(None);
                }
            }
            match (c, next) {
                (b'`', _) => {
                    p = closed_end(b, p)?;
                    continue;
                }
                (b'$', Some(b'{')) if holds_commands(b, p) => {
                    p += 2;
                    let mut code = Code::new(true);
                    code.grammar.substitution(0);
                    code.braces = true;
                    open.push(Nested::Code(code));
                    continue;
                }
                (b'$', Some(b'{')) => {
                    // What starts like this is zsh's only.
                    let zsh = matches!(b.get(p + 2), Some(b'(' | b'$' | b':'))
                        || matches!(open.last(), Some(Nested::Parameter { braces, .. }) if braces.is_some());
                    p = parameter_flags(b, p + 2);
                    open.push(Nested::Parameter {
                        quoted,
                        braces: (zsh && !quoted).then_some(0),
                    });
                    continue;
                }
                (b'$', Some(b'(')) => {
                    p += 2;
                    open.push(Nested::Code(Code::new(b.get(p) != Some(&b'('))));
                    continue;
                }
                (b'$', Some(b'\'')) if !matches!(open.last(), Some(Nested::Quote)) => {
                    p = closed_end(b, p + 1)?;
                    continue;
                }
                (b'$', Some(b'$' | b'#')) => {
                    p += 2;
                    continue;
                }
                (b'$', _) => {
                    p += 1;
                    continue;
                }
                _ => {}
            }
            let closed = match open.last_mut() {
                None | Some(Nested::Parameter { .. }) if c == b'"' => {
                    open.push(Nested::Quote);
                    false
                }
                None => return None,
                Some(Nested::Quote) => c == b'"',
                Some(Nested::Parameter { quoted, braces }) => {
                    if c == b'\'' {
                        p = if *quoted {
                            // An apostrophe in `"${x:?can't}"` for POSIX
                            // shells, a quote for bash.
                            let line = b[p + 1..].iter().find(|&&c| matches!(c, b'\'' | b'\n'));
                            match line {
                                Some(b'\'') => find(b, p + 1, b'\'')?,
                                _ => p,
                            }
                        } else {
                            find(b, p + 1, b'\'')?
                        };
                    }
                    match (c, braces) {
                        (b'{', Some(n)) => *n += 1,
                        (b'}', Some(n)) if *n > 0 => *n -= 1,
                        (b'}', _) => {
                            p += 1;
                            open.pop();
                            if open.is_empty() {
                                return Some(p);
                            }
                            continue;
                        }
                        _ => {}
                    }
                    false
                }
                Some(Nested::Code(code)) => match c {
                    b'"' => {
                        open.push(Nested::Quote);
                        false
                    }
                    b')' => {
                        p += 1;
                        if !code.close(b, p) {
                            continue;
                        }
                        open.pop();
                        continue;
                    }
                    // Whatever touches it: `"${ a; }"`. ksh takes `${ a }` too.
                    b'}' if code.braces && !code.in_word && code.grammar.depth() == 1 => {
                        open.pop();
                        false
                    }
                    _ => {
                        p = code.step(self.src, p)?;
                        continue;
                    }
                },
            };
            p += 1;
            if closed {
                open.pop();
                if open.is_empty() {
                    return Some(p);
                }
            }
        }
    }
}

/// Puts the text of `src` back into tokens of its [`mask`]ed form.
pub(crate) fn unmask(tokens: &mut [TokenDecl], src: &str) {
    for t in tokens {
        let text = &src[t.span.start as usize..t.span.end as usize];
        if t.text != text {
            t.text = text.to_string();
        }
    }
}

/// A `<<WORD` or `<<-WORD`.
struct Heredoc<'a> {
    /// Where the `<<` is.
    at: usize,
    /// The word, as written, and where it ends.
    word: &'a str,
    end: usize,
    /// The word without its quotes: the line that ends the body.
    delimiter: String,
    /// `<<-`: leading tabs do not count.
    strip: bool,
    style: Style,
}

/// How the tokenizer gets to read a heredoc.
#[derive(Clone, Copy, PartialEq)]
enum Style {
    /// As it is: `<<EOF`, `<<\EOF`, `<<'E O F'`.
    Plain,
    /// With `_` for the other characters of the word: `<<End-Of-Usage`.
    Masked,
    /// Not at all (`<<E"O"F`, `<<""`): the body is made a string.
    Body,
}

/// Closers of the braces on one line.
#[derive(Default)]
struct Braces {
    /// End of the line covered (exclusive); 0 for none.
    end: usize,
    /// `(open, close)` in order of `open`.
    pairs: Vec<(usize, usize)>,
    /// Escaped braces, in order.
    escaped: Vec<usize>,
}

/// What [`Walk::nested_end`] is in.
enum Nested {
    /// `"..."`.
    Quote,
    /// `${...}`.
    Parameter {
        /// It is in a `"..."`.
        quoted: bool,
        /// How many `{` are open in it, if they count: outside strings zsh
        /// counts them; for the others the first `}` ends it.
        braces: Option<usize>,
    },
    /// `$(...)`.
    Code(Code),
}

/// The commands of a `$(...)`.
struct Code {
    grammar: Grammar,
    /// It is no `$((...))`.
    commands: bool,
    /// Within a word.
    in_word: bool,
    /// This is a `${ ...; }`.
    braces: bool,
    /// The heredocs whose bodies start at the next line.
    heredocs: Vec<(String, bool)>,
}

impl Code {
    fn new(code: bool) -> Self {
        Self {
            grammar: Grammar::new(code),
            commands: code,
            in_word: false,
            braces: false,
            heredocs: Vec::new(),
        }
    }

    /// Something that belongs to a word, or starts one.
    fn word(&mut self, bare: Option<&str>) {
        if !std::mem::replace(&mut self.in_word, true) {
            self.grammar.word(0, bare);
        }
    }

    /// The `)` before `p`; whether it ends the `$(...)`.
    fn close(&mut self, b: &[u8], p: usize) -> bool {
        let closed = self.grammar.close(|| pattern_goes_on(b, p));
        self.in_word = !self.grammar.expects_word();
        closed == Close::Nothing
    }

    /// Reads what is at `p`, which is no `$`, backslash, `)` or quote but `'`;
    /// returns where it ends.
    fn step(&mut self, src: &str, p: usize) -> Option<usize> {
        let b = src.as_bytes();
        let (c, next) = (b[p], b.get(p + 1).copied());
        // It touches a `<` or `>`.
        let redirected = matches!(b[p - 1], b'<' | b'>');
        let end = match c {
            b' ' | b'\t' | b'\r' => p + 1,
            b'\n' => {
                self.grammar.line_break();
                let mut end = p;
                for (delimiter, strip) in std::mem::take(&mut self.heredocs) {
                    loop {
                        let from = end + 1;
                        if from > b.len() {
                            return None;
                        }
                        end = eol(b, from);
                        if heredoc_line(&src[from..end], strip).1 == delimiter {
                            break;
                        }
                    }
                }
                // The line break after the last body, if any, is read next.
                if end == p {
                    p + 1
                } else {
                    end
                }
            }
            b'#' if !self.in_word
                && !redirected
                && !glob_flags(b, p)
                && (self.commands || !character_code(b, p)) =>
            {
                eol(b, p)
            }
            b'\'' => find(b, p + 1, b'\'')? + 1,
            b'(' => {
                let before = (self.in_word || redirected).then(|| char::from(b[p - 1]));
                let gap = b[p + 1..].iter().find(|c| !matches!(c, b' ' | b'\t'));
                self.grammar
                    .paren(0, before, next == Some(b'('), gap == Some(&b')'));
                p + 1
            }
            b'<' if next == Some(b'<') && self.grammar.in_code() => match Heredoc::at(src, p) {
                Some(doc) => {
                    self.heredocs.push((doc.delimiter, doc.strip));
                    self.grammar.redirect();
                    doc.end
                }
                None => p + if b[p..].starts_with(b"<<<") { 3 } else { 2 },
            },
            b'<' | b'>' => {
                self.grammar.redirect();
                p + 1
            }
            b';' if matches!(next, Some(b';' | b'&' | b'|')) => {
                self.grammar.case_separator();
                p + 2 + usize::from(b[p + 1..].starts_with(b";&"))
            }
            b'&' if redirected || next == Some(b'>') => p + 1,
            b'|' if b[p - 1] == b'>' => p + 1,
            b';' | b'&' | b'|' => {
                self.grammar.separator();
                p + 1
            }
            _ => {
                if !self.in_word {
                    self.word(bare_word(src, p));
                }
                return Some(p + 1);
            }
        };
        self.in_word = c == b'\'';
        Some(end)
    }
}

/// The word at `p` when it is short and plain text: a reserved word is.
fn bare_word(src: &str, p: usize) -> Option<&str> {
    let b = &src.as_bytes()[p..];
    let n = b.iter().take(9).take_while(|&&c| !ends_word(c)).count();
    let bare = b[..n]
        .iter()
        .all(|c| c.is_ascii_alphabetic() || b"{}[]!".contains(c));
    (bare && b.get(n).is_none_or(|&c| ends_word(c))).then(|| &src[p..p + n])
}

/// A blank, a line break or an operator character.
fn ends_word(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n') || b";&|()<>".contains(&c)
}

/// Whether the pattern of a `case` that starts with a `(...)` before `p` goes
/// on, as zsh's `(a|b)c)` does.
fn pattern_goes_on(b: &[u8], p: usize) -> bool {
    let rest = &b[p..];
    let blanks = rest
        .iter()
        .take_while(|c| matches!(c, b' ' | b'\t'))
        .count();
    match rest.get(blanks) {
        Some(b')') => return true,
        Some(b'|') => return rest.get(blanks + 1) != Some(&b'|'),
        _ if blanks > 0 => return false,
        _ => {}
    }
    let mut open = 0usize;
    for &c in rest {
        match c {
            b'(' => open += 1,
            b')' if open == 0 => return true,
            b')' => open -= 1,
            b';' | b'&' => return false,
            c if c.is_ascii_whitespace() => return false,
            _ => {}
        }
    }
    false
}

/// Whether the `#` at `i` starts zsh's flags for a pattern, such as `(#i)`,
/// `(#b)`, `(#a1)`, `(#c0,2)` or `(#qN)`, not a comment.
fn glob_flags(b: &[u8], i: usize) -> bool {
    if i == 0 || b[i - 1] != b'(' {
        return false;
    }
    let len = b[i + 1..]
        .iter()
        .take_while(|&&c| c.is_ascii_alphanumeric() || b",.:-/@*^".contains(&c))
        .count();
    let flags = &b[i + 1..i + 1 + len];
    b.get(i + 1 + len) == Some(&b')')
        && match flags.split_first() {
            Some((b'q', rest)) => !rest.is_empty(),
            Some((b'a', rest)) => !rest.is_empty() && rest.iter().all(u8::is_ascii_digit),
            Some((b'c', rest)) => rest.iter().all(|c| c.is_ascii_digit() || *c == b','),
            Some(_) => flags.iter().all(|c| b"iIlbBmMseuU".contains(c)),
            None => false,
        }
}

/// Whether the `#` at `i`, in arithmetic, is zsh's code of a character, as in
/// `$(( #name + 1 ))`, not a comment in a `( (...) )`.
fn character_code(b: &[u8], i: usize) -> bool {
    let rest = &b[i + 1..b.len().min(i + 80)];
    let line = rest.split(|&c| c == b'\n').next().unwrap_or(rest);
    line.first().is_some_and(|c| !c.is_ascii_whitespace()) && line.windows(2).any(|w| w == b"))")
}

/// Whether the `${` at `i` holds commands, as in ksh and bash 5.3.
fn holds_commands(b: &[u8], i: usize) -> bool {
    matches!(b.get(i + 2), Some(b' ' | b'\t' | b'\n' | b'|'))
}

/// Where the text of a `${` starts, from `p`: after zsh's flags, which are no
/// quotes (`${(s:":)x}`).
fn parameter_flags(b: &[u8], p: usize) -> usize {
    if b.get(p) != Some(&b'(') {
        return p;
    }
    // Flags are short, and a line can hold many `${(`.
    let end = b[p..]
        .iter()
        .take(200)
        .position(|c| matches!(c, b')' | b'\n'));
    match end {
        Some(n) if b[p + n] == b')' => p + n + 1,
        _ => p,
    }
}

impl<'a> Heredoc<'a> {
    /// The heredoc marker at `i`, if it is one: `None` for `<`, `<<<`, without
    /// a word and when a quote in it does not close on its line.
    fn at(src: &'a str, i: usize) -> Option<Self> {
        let after = src[i..].strip_prefix("<<")?;
        if after.starts_with('<') {
            return None;
        }
        let strip = after.starts_with('-');
        let word = after[usize::from(strip)..].trim_start_matches([' ', '\t']);
        let start = src.len() - word.len();
        let mut delimiter = String::new();
        let mut quote = None;
        let mut p = start;
        // Only as far as the word goes: a line can hold many markers.
        while let Some(c) = src[p..].chars().next() {
            match quote {
                None if c.is_ascii() && ends_word(c as u8) => break,
                Some('\'') if c != '\'' && c != '\n' => delimiter.push(c),
                _ if c == '\n' || c == '`' => return None,
                _ if c == '\\' => {
                    let next = src[p + 1..].chars().next().filter(|c| *c != '\n')?;
                    if quote.is_some() && !"$`\"\\".contains(next) {
                        delimiter.push(c);
                    }
                    delimiter.push(next);
                    p += 1 + next.len_utf8();
                    continue;
                }
                None if c == '\'' || c == '"' => quote = Some(c),
                Some(q) if c == q => quote = None,
                _ => delimiter.push(c),
            }
            p += c.len_utf8();
        }
        let word = &src[start..p];
        if word.is_empty() || quote.is_some() {
            return None;
        }
        let bare = word.strip_prefix('\\').unwrap_or(word);
        let quoted =
            word.starts_with(['\'', '"']) && word.get(1..word.len() - 1) == Some(&*delimiter);
        let style = if quoted && !delimiter.is_empty() && !delimiter.contains(&word[..1])
            || bare.bytes().enumerate().all(|(k, c)| word_byte(k, c) == c)
        {
            Style::Plain
        } else if bare.is_ascii() && bare == delimiter {
            Style::Masked
        } else if delimiter.is_ascii() {
            Style::Body
        } else {
            return None;
        };
        Some(Self {
            at: i,
            word,
            end: p,
            delimiter,
            strip,
            style,
        })
    }
}

/// The byte `c`, at `k` in the word of a [`Style::Masked`] heredoc, as the
/// tokenizer gets it.
fn word_byte(k: usize, c: u8) -> u8 {
    if c.is_ascii_alphabetic() || k > 0 && c.is_ascii_digit() {
        c
    } else {
        b'_'
    }
}

/// How many tabs of `line` do not count, and what is left of it to compare
/// with a heredoc's delimiter.
fn heredoc_line(line: &str, strip: bool) -> (usize, &str) {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let text = if strip {
        line.trim_start_matches('\t')
    } else {
        line
    };
    (line.len() - text.len(), text)
}

fn is_gap(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// The first `c` from `p`.
fn find(b: &[u8], p: usize, c: u8) -> Option<usize> {
    let n = b.get(p..)?.iter().position(|&x| x == c)?;
    Some(p + n)
}

/// The end of the line of `p`, before its line break.
fn eol(b: &[u8], p: usize) -> usize {
    find(b, p, b'\n').unwrap_or(b.len())
}

impl Braces {
    fn of_line(b: &[u8], from: usize, end: usize) -> Self {
        let (mut open, mut pairs, mut escaped) = (Vec::new(), Vec::new(), Vec::new());
        let mut p = from;
        while p < end {
            match b[p] {
                b'\\' => {
                    if p + 1 < end && matches!(b[p + 1], b'{' | b'}') {
                        escaped.push(p + 1);
                    }
                    p += 1;
                }
                b'{' => open.push(p),
                b'}' => pairs.extend(open.pop().map(|o| (o, p))),
                _ => {}
            }
            p += 1;
        }
        pairs.sort_unstable();
        Self {
            end,
            pairs,
            escaped,
        }
    }
}

/// End of the quoted text whose quote is at `open`, honouring backslashes, or
/// `None` when it does not close.
fn closed_end(b: &[u8], open: usize) -> Option<usize> {
    let mut p = open + 1;
    loop {
        match *b.get(p)? {
            b'\\' => p += 2,
            c if c == b[open] => return Some(p + 1),
            _ => p += 1,
        }
    }
}

/// [`closed_end`], or the end of the input.
fn quoted_end(b: &[u8], open: usize) -> usize {
    closed_end(b, open).unwrap_or(b.len())
}
