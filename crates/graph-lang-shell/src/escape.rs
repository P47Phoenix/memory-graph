//! Backslash escapes outside quotes (#471).
//!
//! The shared tokenizer has no rule for them: it reads the `"` of `\"` as
//! the start of a string, which then swallows the file up to the next `"`.
//! [`mask`] finds every such escape and overwrites it with neutral
//! characters of the same width; the masked source is tokenized and scanned,
//! and [`unmask`] puts the real text back, so spans and texts are exact.
//!
//! | where | what a backslash does |
//! |---|---|
//! | outside quotes, `case` patterns, `[[ ... ]]` | escapes the next character |
//! | `"..."`, `` `...` ``, `$'...'` | escapes, inside the one literal token |
//! | `'...'`, heredoc bodies | nothing |
//! | before a line break | joins the lines: the only `\` left unmasked |
//!
//! To know where it is, the walk skips quotes, comments, `$` words and
//! heredocs exactly as the tokenizer's `shell_words` dialect lexes them; a
//! test checks that the two agree. The exception is a `"$(...)"` that never
//! closes, where they may differ until the next quote.
use graph_core::TokenDecl;

/// `src` with every escape outside quotes masked, or `None` when it has none.
/// The result has the same length and the same line breaks. The `$` of a
/// `${` that its line does not close is masked too: the tokenizer would read
/// to the end of the line at each one.
pub(crate) fn mask(src: &str) -> Option<String> {
    let mut w = Walk {
        src,
        b: src.as_bytes(),
        i: 0,
        masks: Vec::new(),
        braces: Braces::default(),
        heredocs: Vec::new(),
        parens: Vec::new(),
        nest_off: false,
    };
    w.run();
    if w.masks.is_empty() {
        return None;
    }
    let mut out = src.as_bytes().to_vec();
    for p in w.masks {
        // Same class in the tokenizer as the character it hides.
        out[p] = if b"+-*/%=<>!&|^~?@".contains(&out[p]) {
            b'%'
        } else {
            b','
        };
    }
    String::from_utf8(out).ok()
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

struct Walk<'a> {
    src: &'a str,
    b: &'a [u8],
    i: usize,
    /// Offsets (all ASCII) to overwrite.
    masks: Vec<usize>,
    braces: Braces,
    /// Heredocs whose bodies start at the next line: (delimiter, `<<-`).
    heredocs: Vec<(&'a str, bool)>,
    /// Open parentheses: whether each is arithmetic, where `<<` shifts.
    parens: Vec<bool>,
    /// A `"$(...)"` ran to the end of the input unclosed: no more attempts.
    nest_off: bool,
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

impl Walk<'_> {
    fn run(&mut self) {
        while self.i < self.b.len() {
            let i = self.i;
            let next = self.b.get(i + 1).copied();
            self.i = match self.b[i] {
                b'\\' => self.escape(i),
                b'\n' => {
                    self.i = i + 1;
                    self.heredoc_bodies();
                    self.i
                }
                b'#' if self.comment_at(i) => self.line_end(i),
                b'$' => match next {
                    Some(b'\'') => quoted_end(self.b, i + 1),
                    Some(b'{') => self.parameter(i),
                    // `$#`, `$$`: one word, not a comment or another `$`.
                    Some(b'#' | b'$') => i + 2,
                    _ => i + 1,
                },
                b'\'' => match self.b[i + 1..].iter().position(|&c| c == b'\'') {
                    Some(p) => i + p + 2,
                    None => self.line_end(i),
                },
                b'"' => self.double_quoted(i),
                b'`' => quoted_end(self.b, i),
                b'<' if i == 0 || self.b[i - 1] != b'<' || self.masks.last() == Some(&(i - 1)) => {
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
        }
    }

    /// The `\` at `i`; returns where to go on.
    fn escape(&mut self, i: usize) -> usize {
        match self.b.get(i + 1) {
            // A line continuation stays as it is.
            None | Some(b'\n') => i + 1,
            Some(b'\r') if self.b.get(i + 2) == Some(&b'\n') => i + 1,
            Some(&c) => {
                self.masks.push(i);
                if c.is_ascii_punctuation() && c != b'_' {
                    self.masks.push(i + 1);
                    if c == b'$' && self.lone_brace(i + 2) {
                        self.masks.push(i + 2);
                        return i + 3;
                    }
                    i + 2
                } else if c.is_ascii_whitespace() && self.b.get(i + 2) == Some(&b'#') {
                    // `\ #` is one word, not the start of a comment.
                    self.masks.push(i + 2);
                    i + 3
                } else {
                    // Nothing to hide: a letter or a space opens nothing.
                    i + 1
                }
            }
        }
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
        self.masks.last().is_none_or(|&m| m + 1 != i)
            && self.src[..i]
                .chars()
                .next_back()
                .is_none_or(|c| c.is_whitespace() || c == '\u{feff}' || ";&|()".contains(c))
    }

    /// The line break ending the line of `i` (or the end), before a `\r`.
    fn line_end(&self, i: usize) -> usize {
        let end = self.eol(i);
        if end > i + 1 && self.b[end - 1] == b'\r' {
            end - 1
        } else {
            end
        }
    }

    fn eol(&self, i: usize) -> usize {
        self.b[i..]
            .iter()
            .position(|&c| c == b'\n')
            .map_or(self.b.len(), |p| i + p)
    }

    /// `${...}` at `i`: one token when it closes on its line. An escaped
    /// brace in it does not count.
    fn parameter(&mut self, i: usize) -> usize {
        if i >= self.braces.end {
            self.braces = Braces::of_line(self.b, i, self.eol(i));
        }
        let pairs = &self.braces.pairs;
        match pairs.binary_search_by_key(&(i + 1), |p| p.0) {
            Ok(k) => {
                let close = pairs[k].1;
                let e = &self.braces.escaped;
                let from = e.partition_point(|&p| p < i);
                let to = e.partition_point(|&p| p < close);
                self.masks.extend_from_slice(&e[from..to]);
                close + 1
            }
            Err(_) => {
                // One `$` token either way, and the tokenizer neither looks
                // for the end again nor finds it at an escaped brace.
                self.masks.push(i);
                i + 1
            }
        }
    }

    fn double_quoted(&mut self, i: usize) -> usize {
        if !self.nest_off {
            match double_quoted_end(self.b, i + 1, 0) {
                Some((end, true)) => return end.min(self.b.len()),
                Some(_) => {}
                None => self.nest_off = true,
            }
        }
        quoted_end(self.b, i)
    }

    /// `<<WORD`, `<<-WORD`, `<<'WORD'`, `<<\WORD` at `i`: where the marker
    /// ends.
    fn heredoc_marker(&mut self, i: usize) -> Option<usize> {
        if self.parens.last() == Some(&true) {
            return None;
        }
        let after = self.src[i..].strip_prefix("<<")?;
        if after.starts_with('<') {
            return None;
        }
        let strip = after.starts_with('-');
        let word = after[usize::from(strip)..].trim_start_matches([' ', '\t']);
        let at = self.b.len() - word.len();
        let q = word.chars().next()?;
        if q == '\'' || q == '"' {
            // Only as far as the quote: a line can hold many markers.
            let len = word[1..].find([q, '\n'])?;
            let delim = &word[1..1 + len];
            if delim.is_empty() || !word[1 + len..].starts_with(q) {
                return None;
            }
            self.heredocs.push((delim, strip));
            return Some(at + delim.len() + 2);
        }
        let name = word.strip_prefix('\\').unwrap_or(word);
        if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            return None;
        }
        let n = name
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(name.len());
        self.heredocs.push((&name[..n], strip));
        Some(at + (word.len() - name.len()) + n)
    }

    /// Skips the bodies of the pending heredocs, which start at `self.i`.
    fn heredoc_bodies(&mut self) {
        for (delim, strip) in std::mem::take(&mut self.heredocs) {
            let mut p = self.i;
            if p >= self.b.len() {
                break;
            }
            let mut end = self.b.len();
            while p < self.b.len() {
                let eol = self.eol(p);
                let line = &self.src[p..eol];
                let line = line.strip_suffix('\r').unwrap_or(line);
                let body = if strip {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                if body == delim {
                    end = p + line.len();
                    break;
                }
                p = eol + 1;
            }
            self.i = end;
            // Past the terminator's line break, to the next body.
            let eol = self.eol(end);
            if eol == self.b.len() {
                break;
            }
            self.i = eol + 1;
        }
    }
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

/// End of the quoted text whose quote is at `open`, honouring backslashes.
fn quoted_end(b: &[u8], open: usize) -> usize {
    let mut p = open + 1;
    while p < b.len() {
        match b[p] {
            b'\\' => p += 2,
            c if c == b[open] => return p + 1,
            _ => p += 1,
        }
    }
    b.len()
}

/// Deepest nesting of quotes and `$(...)` followed, as in the tokenizer.
const NEST_MAX: usize = 64;

/// End of the `"..."` whose text starts at `p`, and whether it holds a
/// `$(...)`, whose own quotes nest. `None` when either never closes.
fn double_quoted_end(b: &[u8], mut p: usize, depth: usize) -> Option<(usize, bool)> {
    if depth > NEST_MAX {
        return None;
    }
    let mut subst = false;
    while p < b.len() {
        match b[p] {
            b'\\' => p += 2,
            b'"' => return Some((p + 1, subst)),
            b'$' if b.get(p + 1) == Some(&b'(') => {
                p = substitution_end(b, p + 2, depth + 1)?;
                subst = true;
            }
            _ => p += 1,
        }
    }
    None
}

/// End of the `$(...)` whose text starts at `p`.
fn substitution_end(b: &[u8], mut p: usize, depth: usize) -> Option<usize> {
    if depth > NEST_MAX {
        return None;
    }
    let mut parens = 1usize;
    while p < b.len() {
        match b[p] {
            b'\\' => p += 2,
            b'(' => {
                parens += 1;
                p += 1;
            }
            b')' => {
                parens -= 1;
                p += 1;
                if parens == 0 {
                    return Some(p);
                }
            }
            b'"' => p = double_quoted_end(b, p + 1, depth + 1)?.0,
            q @ (b'\'' | b'`') => p += 2 + b[p + 1..].iter().position(|&c| c == q)?,
            _ => p += 1,
        }
    }
    None
}
