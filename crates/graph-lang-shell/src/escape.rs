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
//! them never closes, the plain rule takes over: up to the next `"`. A
//! `${...}` ends at its first `}`, but in zsh, outside strings, at the one that
//! balances it: `${1//{}/x}`. That is for files read the loose way (`lib.rs`).
//!
//! To know where it is, the walk skips comments, `$` words and the rest
//! exactly as the tokenizer's `shell_words` dialect lexes the masked source;
//! a test checks that the two agree.
use crate::grammar::{Close, Grammar};
use graph_core::TokenDecl;

/// Stands for the `$` of a `${ command; }` on more lines, for the scanner.
pub(crate) const COMMANDS: u8 = 1;

/// A source as the tokenizer reads it.
pub(crate) struct Masked {
    /// As long as the source, with the same line breaks; `None` when nothing
    /// is masked.
    pub(crate) text: Option<String>,
    /// Offsets of the escaped blanks, in order: `a\ b` is one word.
    pub(crate) blanks: Vec<usize>,
    /// Offsets of the bodies of here-documents, in order.
    pub(crate) bodies: Vec<usize>,
}

/// `src` with everything masked that the tokenizer would misread. For `zsh` a
/// `${...}` outside strings ends at the brace that balances it, for the others
/// at the first `}`.
pub(crate) fn mask(src: &str, zsh: bool) -> Masked {
    let mut w = Walk::new(src, zsh);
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
    /// See [`Masked::bodies`].
    bodies: Vec<usize>,
    braces: Braces,
    /// Heredocs whose bodies start at the next line.
    heredocs: Vec<Heredoc>,
    /// Their line goes on after a `\`, so the bodies start further down.
    continued: bool,
    /// Open parentheses: whether each is arithmetic, where `<<` shifts.
    parens: Vec<bool>,
    /// A string with a `$(...)` or `${...}` ran to the end of the input
    /// unclosed: no more attempts, which keeps the walk linear.
    strings_off: bool,
    /// The same for a `${...}` outside strings.
    parameters_off: bool,
    /// From where on the `{` in a `${...}` count, as zsh has it.
    balance_from: usize,
    /// How many heredocs' bodies could not be made strings: not found, mostly.
    /// After [`MISSES`] of them it looks for no more.
    misses: usize,
    /// The strings, comments, `${...}` and heredoc bodies it saw.
    #[cfg(test)]
    pub(crate) seen: Vec<(usize, usize)>,
}

impl<'a> Walk<'a> {
    pub(crate) fn new(src: &'a str, zsh: bool) -> Self {
        Self {
            src,
            b: src.as_bytes(),
            i: 0,
            masks: Vec::new(),
            blanks: Vec::new(),
            bodies: Vec::new(),
            braces: Braces::default(),
            heredocs: Vec::new(),
            continued: false,
            parens: Vec::new(),
            strings_off: false,
            parameters_off: false,
            balance_from: if zsh { 0 } else { usize::MAX },
            misses: 0,
            #[cfg(test)]
            seen: Vec::new(),
        }
    }

    /// The source with the masks applied.
    pub(crate) fn masked(self) -> Masked {
        let mut out = Vec::new();
        if !self.masks.is_empty() {
            out.extend_from_slice(self.b);
        }
        for (p, c) in self.masks {
            out[p] = c;
        }
        Masked {
            text: String::from_utf8(out).ok().filter(|t| !t.is_empty()),
            blanks: self.blanks,
            bodies: self.bodies,
        }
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
                    if no_comment(self.b, i, self.parens.last() == Some(&true)) {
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

    /// Whether a `{` at `i`, after `\$`, is not closed in its word.
    fn lone_brace(&self, i: usize) -> bool {
        self.b.get(i) == Some(&b'{')
            && self.b[i + 1..]
                .iter()
                .find(|&&c| c == b'}' || c.is_ascii_whitespace() || b"\\\"'`;&|()<>{".contains(&c))
                != Some(&b'}')
    }

    /// The line break at `i` after a `\`.
    fn continuation(&mut self, i: usize) -> usize {
        self.continued |= !self.heredocs.is_empty();
        i + 1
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
            if let Some(mut end) = self.end(i) {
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
        let end = if self.strings_off { None } else { self.end(i) };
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
        let doc = Heredoc::at(self.src, i);
        let end = match &doc {
            Some(doc) if doc.plain => doc.end,
            _ => {
                self.hide(i + 1);
                // The word is read as any other.
                i + 2
            }
        };
        self.heredocs.extend(doc);
        Some(end)
    }

    /// Skips the bodies of the pending heredocs, which start at `self.i`.
    fn heredoc_bodies(&mut self) {
        let docs = std::mem::take(&mut self.heredocs);
        // The tokenizer knows of all of a line's heredocs or of none, or it
        // would look for the bodies in the wrong place.
        let continued = std::mem::take(&mut self.continued);
        let hidden = continued || docs.iter().any(|d| !d.plain);
        for doc in docs.iter().filter(|d| hidden && d.plain) {
            self.hide(doc.at + 1);
            if self.b[doc.word] == b'\\' {
                self.hide(doc.word);
            }
        }
        for doc in &docs {
            let start = self.i;
            if start >= self.b.len() || hidden && self.misses == MISSES {
                break;
            }
            let end = match doc.body_end(self.src, start) {
                None if hidden => start,
                // As the tokenizer has it.
                end => end.unwrap_or(self.b.len()),
            };
            let mut body = self.src[start..end].trim_start_matches(is_gap);
            let from = end - body.len();
            if hidden {
                body = body.trim_end_matches(is_gap);
                let lines = body.contains('\n') || body.starts_with(|c: char| c.is_ascii());
                if !lines || !body.ends_with(|c: char| c.is_ascii()) {
                    // Read as code: `a[1<<2]=3` holds no heredoc.
                    self.misses += 1;
                    continue;
                }
                self.literal(from, from + body.len());
            }
            self.bodies.push(from);
            #[cfg(test)]
            if !body.is_empty() {
                self.seen.push((from, from + body.len()));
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
    fn end(&mut self, i: usize) -> Option<usize> {
        if i >= self.balance_from {
            let mut open_at = usize::MAX;
            let end = self.nested_end(i, Some(&mut open_at));
            if end.is_some() {
                return end;
            }
            // ksh's `${x%{*}`: the ones up to there would not end either.
            self.balance_from = open_at;
        }
        self.nested_end(i, None)
    }

    /// [`Self::end`]; with `balance` the braces in a `${...}` outside strings
    /// count, and it gets the end of the line on which one had to end.
    fn nested_end(&self, i: usize, mut balance: Option<&mut usize>) -> Option<usize> {
        let b = self.b;
        let mut open: Vec<Nested> = Vec::new();
        let mut p = i;
        loop {
            let c = *b.get(p)?;
            // What opens and closes the same way everywhere.
            if c == b'\\' {
                if let Some(Nested::Code(code)) = open.last_mut() {
                    if b.get(p + 1) != Some(&b'\n') {
                        code.grammar.word(0, None);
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
                    code.grammar.word(0, None);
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
                    p += 2;
                    open.push(Nested::Parameter {
                        quoted,
                        braces: (balance.is_some() && !quoted).then_some(0),
                        one_line: None,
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
                (b'$', Some(b'$')) => {
                    p += 2;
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
                Some(Nested::Parameter {
                    quoted,
                    braces,
                    one_line,
                }) => {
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
                        (b'{', Some(n)) => {
                            *n += 1;
                            one_line.get_or_insert(true);
                        }
                        (b'\n', Some(_)) if *one_line.get_or_insert(false) => {
                            **balance.as_mut()? = p;
                            return None;
                        }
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
                    // Whatever touches it: `"${ a; }"`. ksh takes `${ a }` too.
                    b'}' if code.braces && !code.grammar.in_word && code.grammar.depth() == 1 => {
                        open.pop();
                        false
                    }
                    _ => {
                        let (end, closed) = code.step(self.src, p)?;
                        p = end;
                        if closed {
                            open.pop();
                        }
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

/// How many failed searches for a heredoc's end are affordable.
const MISSES: usize = 100;

/// A `<<WORD` or `<<-WORD`.
struct Heredoc {
    /// Where the `<<` is.
    at: usize,
    /// Where the word is, and where it ends.
    word: usize,
    end: usize,
    /// The word without its quotes: the line that ends the body.
    delimiter: String,
    /// `<<-`: leading tabs do not count.
    strip: bool,
    /// The tokenizer reads it as it is: `<<EOF`, `<<\EOF`, `<<'E O F'`. If not
    /// (`<<End-Of-Usage`, `<<E"O"F`, `<<""`), the body is made a string.
    plain: bool,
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
        /// Whether a `{` in it came before a line break. Then it has to end on
        /// that line: ksh's `${x%{*}` would take in what follows.
        one_line: Option<bool>,
    },
    /// `$(...)`.
    Code(Code),
}

/// The commands of a `$(...)`.
struct Code {
    grammar: Grammar,
    /// This is a `${ ...; }`.
    braces: bool,
    /// The heredocs whose bodies start at the next line.
    heredocs: Vec<Heredoc>,
}

impl Code {
    fn new(code: bool) -> Self {
        Self {
            grammar: Grammar::new(code),
            braces: false,
            heredocs: Vec::new(),
        }
    }

    /// Reads what is at `p`, which is no `$`, backslash or quote but `'`;
    /// returns where it ends, and whether that ends the `$(...)`.
    fn step(&mut self, src: &str, p: usize) -> Option<(usize, bool)> {
        let b = src.as_bytes();
        let (c, before) = (b[p], b[p - 1]);
        let next = b.get(p + 1).copied().unwrap_or(0);
        let end = match c {
            b' ' | b'\t' | b'\r' => {
                self.grammar.in_word = false;
                p + 1
            }
            b'\n' => {
                self.grammar.separator();
                let mut end = p;
                for doc in std::mem::take(&mut self.heredocs) {
                    end = eol(b, doc.body_end(src, end + 1)?);
                }
                // The line break after the last body, if any, is read next.
                end.max(p + 1)
            }
            b'#' if !self.grammar.in_word
                && !matches!(before, b'<' | b'>')
                && !no_comment(b, p, self.grammar.in_data()) =>
            {
                eol(b, p)
            }
            b'\'' => find(b, p + 1, b'\'')? + 1,
            _ if b";&|()<>".contains(&c) => {
                if c == b'<' && before != b'<' && self.grammar.in_code() {
                    self.heredocs.extend(Heredoc::at(src, p));
                }
                let gap = b[p + 1..].iter().find(|c| !matches!(c, b' ' | b'\t'));
                let empty = c == b'(' && gap == Some(&b')');
                let (len, closed) = self.grammar.operator(0, c, before, next, empty);
                return Some((p + len, closed == Close::Outside));
            }
            _ => {
                if !self.grammar.in_word {
                    self.grammar.word(0, bare_word(src, p));
                }
                p + 1
            }
        };
        Some((end, false))
    }
}

/// The word at `p` when it is as short as the reserved words.
fn bare_word(src: &str, p: usize) -> Option<&str> {
    let word = src.as_bytes()[p..].iter().take(9);
    src.get(p..p + word.take_while(|&&c| !ends_word(c)).count())
}

/// A blank, a line break or an operator character.
fn ends_word(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n') || b";&|()<>".contains(&c)
}

/// Whether the `#` at `i` is zsh's, and starts no comment: the code of a
/// character in arithmetic, as in `$(( #name + 1 ))`, or the flags for a
/// pattern, such as `(#i)`, `(#b)`, `(#a1)`, `(#c0,2)` or `(#qN)`.
fn no_comment(b: &[u8], i: usize, arithmetic: bool) -> bool {
    if arithmetic && b.get(i + 1).is_some_and(|c| !c.is_ascii_whitespace()) {
        return true;
    }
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

/// Whether the `${` at `i` holds commands, as in ksh and bash 5.3.
fn holds_commands(b: &[u8], i: usize) -> bool {
    matches!(b.get(i + 2), Some(b' ' | b'\t' | b'\n' | b'|'))
}

impl Heredoc {
    /// The heredoc marker at `i`, if it is one: `None` for `<`, `<<<`, without
    /// a word, when a quote in it does not close on its line, and when it is
    /// too long to be one: a line can hold many markers.
    fn at(src: &str, i: usize) -> Option<Self> {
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
        while let Some(c) = src[p..].chars().next() {
            let next = src[p + c.len_utf8()..].chars().next();
            match quote {
                None if c.is_ascii() && ends_word(c as u8) => break,
                Some('\'') if c != '\'' && c != '\n' => delimiter.push(c),
                _ if c == '\n' || p - start > 200 => return None,
                // `$'...'`, marked by the `\\` that escapes in it, and `$"..."`.
                None if c == '$' && next == Some('\'') => {
                    quote = Some('\\');
                    p += 1;
                }
                None if c == '$' && next == Some('"') => {}
                Some('\\') if c == '\'' => quote = None,
                _ if c == '\\' => {
                    let next = next.filter(|c| *c != '\n')?;
                    if quote == Some('"') && !"$`\"\\".contains(next) {
                        delimiter.push(c);
                    }
                    delimiter.push(next);
                    p += next.len_utf8();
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
        let plain = quoted && !delimiter.is_empty() && !delimiter.contains(&word[..1])
            || bare.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && bare.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
        (plain || delimiter.is_ascii()).then_some(Self {
            at: i,
            word: start,
            end: p,
            delimiter,
            strip,
            plain,
        })
    }

    /// Where the line that ends its body ends, from `p`.
    fn body_end(&self, src: &str, mut p: usize) -> Option<usize> {
        while p <= src.len() {
            let end = eol(src.as_bytes(), p);
            let line = src[p..end].strip_suffix('\r').unwrap_or(&src[p..end]);
            let text = if self.strip {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if text == self.delimiter {
                return Some(p + line.len());
            }
            p = end + 1;
        }
        None
    }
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
