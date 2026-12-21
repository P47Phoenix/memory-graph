//! YAML: a line scanner over block structure, with flow collections,
//! quoted scalars and block scalars lexed as they come (one pass, no
//! rescans).
//!
//! Each content line is read at its indentation (ASCII spaces only): a
//! `- ` opens a sequence item, `key:` (plain, `"quoted"` or `'quoted'`,
//! followed by a space or the line end) a mapping key. Open keys and items
//! sit on a stack; a line closes every entry indented as far or further,
//! except that a key whose value is empty keeps a `- ` sequence at its own
//! indentation (`key:\n- a`). A key's symbol ends at the last token before
//! the line that closes it, so it covers its whole block. `---` and `...`
//! at column 0 close everything (multi-document files).
//!
//! Not symbols: explicit `? key` / `: value` pairs, keys inside flow
//! collections (`{a: 1}`), the merge key `<<`, and anything deeper than
//! [`MAX_DEPTH`] (a sequence item counts as a level).
use crate::{line_end, trim_cr, Out, MAX_DEPTH, PLAIN_TOKENIZER as PLAIN};
use graph_core::{Extraction, SymbolKind, TokenClass};

pub(crate) fn extract(src: &str) -> Extraction {
    let mut y = Yaml {
        src,
        b: src.as_bytes(),
        out: Out::new(src),
        stack: Vec::new(),
        err: false,
        off_dq: false,
        off_sq: false,
    };
    let mut i = if src.starts_with('\u{feff}') { 3 } else { 0 };
    while i < y.b.len() {
        i = y.line(i);
    }
    y.pop_all();
    let err = y.err;
    y.out.finish(err)
}

/// An open mapping key or sequence item.
struct Entry {
    /// Byte column of the key or the `-` on its line.
    col: usize,
    key: bool,
    /// A key with nothing after its `:` (a block follows).
    empty: bool,
    slot: Option<usize>,
}

struct Yaml<'a> {
    src: &'a str,
    b: &'a [u8],
    out: Out<'a>,
    stack: Vec<Entry>,
    err: bool,
    /// After one `"` (or `'`) scalar never closed, later ones end at their
    /// line end instead of scanning the rest of the file again.
    off_dq: bool,
    off_sq: bool,
}

fn is_blank(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

/// Whether `i` is the line end or a blank (what must follow `-`, `?` and
/// the `:` of a key).
fn ends_word(b: &[u8], i: usize, le: usize) -> bool {
    i >= le || is_blank(b[i])
}

fn skip_blank(b: &[u8], mut p: usize, le: usize) -> usize {
    while p < le && is_blank(b[p]) {
        p += 1;
    }
    p
}

/// Characters a plain scalar (and so a plain key) cannot start with.
fn is_indicator(c: u8) -> bool {
    matches!(
        c,
        b',' | b'['
            | b']'
            | b'{'
            | b'}'
            | b'#'
            | b'&'
            | b'*'
            | b'!'
            | b'|'
            | b'>'
            | b'%'
            | b'@'
            | b'`'
    )
}

/// `---` or `...` at `p` (a line start), alone or followed by a blank.
fn is_doc_marker(b: &[u8], p: usize, le: usize) -> bool {
    le >= p + 3 && (&b[p..p + 3] == b"---" || &b[p..p + 3] == b"...") && ends_word(b, p + 3, le)
}

impl Yaml<'_> {
    fn pop_all(&mut self) {
        while let Some(e) = self.stack.pop() {
            self.out.close(e.slot);
        }
    }

    fn comment(&mut self, p: usize, mut le: usize) {
        while le > p && is_blank(self.b[le - 1]) {
            le -= 1;
        }
        self.out.lit(p, le, TokenClass::Comment);
    }

    /// Plain text from `p` to the line end `le`, then a trailing comment.
    fn rest(&mut self, p: usize, le: usize) {
        let b = self.b;
        let p = skip_blank(b, p, le);
        let mut j = p;
        while j < le && !(b[j] == b'#' && (j == p || is_blank(b[j - 1]))) {
            j += 1;
        }
        self.out.chunk(p, j, PLAIN);
        if j < le {
            self.comment(j, le);
        }
    }

    /// The rest of the line holding byte `end` (after a quoted scalar or a
    /// flow collection), and the start of the next line.
    fn after(&mut self, end: usize) -> usize {
        let nl = line_end(self.b, end);
        let le = trim_cr(self.b, end, nl);
        self.rest(end, le);
        nl + 1
    }

    /// One line starting at `ls`; returns where the next one starts (past
    /// any lines a block scalar, quoted scalar or flow collection took).
    fn line(&mut self, ls: usize) -> usize {
        let b = self.b;
        let nl = line_end(b, ls);
        let next = nl + 1;
        let le = trim_cr(b, ls, nl);
        let mut c = ls;
        while c < le && b[c] == b' ' {
            c += 1;
        }
        let p = skip_blank(b, c, le);
        if p == le {
            return next;
        }
        if b[p] == b'#' {
            self.comment(p, le);
            return next;
        }
        if p > c {
            // A tab in the indentation of a content line.
            self.err = true;
        }
        let col = c - ls;
        if p == ls && is_doc_marker(b, p, le) {
            self.pop_all();
            self.out.chunk(p, p + 3, PLAIN);
            if b[p] == b'-' {
                return self.value(p + 3, le, -1).0;
            }
            self.rest(p + 3, le);
            return next;
        }
        let dash = b[p] == b'-' && ends_word(b, p + 1, le);
        while let Some(top) = self.stack.last() {
            let keep = top.col < col || (top.col == col && top.key && top.empty && dash);
            if keep {
                break;
            }
            let e = self.stack.pop().expect("non-empty");
            self.out.close(e.slot);
        }
        self.nodes(ls, p, le)
    }

    /// The nodes of a line from its first content byte `p`: any `- `
    /// items, then a key and its value, or a value.
    fn nodes(&mut self, ls: usize, mut p: usize, le: usize) -> usize {
        let b = self.b;
        let next = line_end(b, le) + 1;
        // The column of the node owning a plain value on this line: the
        // last `- ` here, else the line's indentation (a block scalar after
        // `- |` runs while lines are indented past the dash, not the `|`).
        let mut owner = (p - ls) as isize;
        loop {
            let col = p - ls;
            let c0 = b[p];
            if c0 == b'-' && ends_word(b, p + 1, le) {
                self.out.chunk(p, p + 1, PLAIN);
                self.stack.push(Entry {
                    col,
                    key: false,
                    empty: true,
                    slot: None,
                });
                owner = col as isize;
                p = skip_blank(b, p + 1, le);
            } else if (c0 == b'?' || c0 == b':') && ends_word(b, p + 1, le) {
                // An explicit key or value: tokens only.
                self.out.chunk(p, p + 1, PLAIN);
                return self.value(p + 1, le, col as isize).0;
            } else if c0 == b'&' || c0 == b'!' {
                let q = prop_end(b, p, le);
                self.out.chunk(p, q, PLAIN);
                p = skip_blank(b, q, le);
            } else if let Some((kend, colon)) = self.key_at(p, le) {
                let depth = self.stack.len() + 1;
                let quoted = c0 == b'"' || c0 == b'\'';
                let first = self.out.tokens.len();
                if quoted {
                    self.out.lit(p, kend, TokenClass::Literal);
                } else {
                    self.out.chunk(p, kend, PLAIN);
                }
                let text = &self.src[p..kend];
                let name = if quoted { crate::unquote(text) } else { text };
                let slot = if self.out.tokens.len() > first
                    && depth <= MAX_DEPTH
                    && !(name.trim() == "<<" && !quoted)
                {
                    self.out
                        .open(name, SymbolKind::Variable, "key", first, depth)
                } else {
                    None
                };
                self.out.chunk(colon, colon + 1, PLAIN);
                let (nx, empty) = self.value(colon + 1, le, col as isize);
                self.stack.push(Entry {
                    col,
                    key: true,
                    empty,
                    slot,
                });
                return nx;
            } else {
                return self.value(p, le, owner).0;
            }
            if p == le {
                return next;
            }
            if b[p] == b'#' {
                self.comment(p, le);
                return next;
            }
        }
    }

    /// An implicit key at `p`: `(end of the key text, position of its :)`.
    fn key_at(&self, p: usize, le: usize) -> Option<(usize, usize)> {
        let b = self.b;
        let c0 = b[p];
        if c0 == b'"' || c0 == b'\'' {
            let q = single_line_quote_end(b, p, le)?;
            let r = skip_blank(b, q, le);
            return (r < le && b[r] == b':' && ends_word(b, r + 1, le)).then_some((q, r));
        }
        if is_indicator(c0) {
            return None;
        }
        let mut j = p;
        while j < le {
            match b[j] {
                b':' if ends_word(b, j + 1, le) => {
                    let mut k = j;
                    while k > p && is_blank(b[k - 1]) {
                        k -= 1;
                    }
                    return (k > p).then_some((k, j));
                }
                b'#' if j > p && is_blank(b[j - 1]) => return None,
                _ => j += 1,
            }
        }
        None
    }

    /// A node's value from `p` on a line ending at `le`, where `parent` is
    /// the column of the node that owns it (`-1` at document level).
    /// Returns where the next line starts and whether the value was empty
    /// (a block follows on the next lines).
    fn value(&mut self, p: usize, le: usize, parent: isize) -> (usize, bool) {
        let b = self.b;
        let next = line_end(b, le) + 1;
        let mut p = skip_blank(b, p, le);
        while p < le && (b[p] == b'&' || b[p] == b'!') {
            let q = prop_end(b, p, le);
            self.out.chunk(p, q, PLAIN);
            p = skip_blank(b, q, le);
        }
        if p == le {
            return (next, true);
        }
        if b[p] == b'#' && (p == 0 || matches!(b[p - 1], b' ' | b'\t' | b'\n')) {
            self.comment(p, le);
            return (next, true);
        }
        match b[p] {
            b'|' | b'>' => {
                let mut q = p + 1;
                while q < le && matches!(b[q], b'0'..=b'9' | b'+' | b'-') {
                    q += 1;
                }
                let r = skip_blank(b, q, le);
                if r == le || (b[r] == b'#' && r > q) {
                    self.out.chunk(p, q, PLAIN);
                    if r < le {
                        self.comment(r, le);
                    }
                    return (self.block_scalar(next, parent), false);
                }
            }
            b'[' | b'{' => {
                let end = self.flow(p);
                return (self.after(end), false);
            }
            b'"' | b'\'' => {
                let end = self.quoted(p);
                return (self.after(end), false);
            }
            _ => {}
        }
        self.rest(p, le);
        (next, false)
    }

    /// Block scalar content from line `start`: blank lines and lines
    /// indented past `parent`, each tokenized on its own. Returns the start
    /// of the first line after it.
    fn block_scalar(&mut self, start: usize, parent: isize) -> usize {
        let b = self.b;
        let mut n = start;
        while n < b.len() {
            let nl = line_end(b, n);
            let le = trim_cr(b, n, nl);
            let mut c = n;
            while c < le && b[c] == b' ' {
                c += 1;
            }
            if b[c..le].iter().all(|&x| is_blank(x)) {
                n = nl + 1;
                continue;
            }
            if (c - n) as isize <= parent || (c == n && is_doc_marker(b, n, le)) {
                break;
            }
            self.out.chunk(c, le, PLAIN);
            n = nl + 1;
        }
        n
    }

    /// A flow collection opening at `p`, through its matching close (or the
    /// end of the source, flagged): quoted scalars are literals, comments
    /// comments, the rest plain tokens line by line. Returns the end.
    fn flow(&mut self, p: usize) -> usize {
        let b = self.b;
        let mut stack: Vec<u8> = Vec::new();
        let mut seg = p;
        let mut j = p;
        let mut prev = b'[';
        while j < b.len() {
            let c = b[j];
            match c {
                b'\n' => {
                    self.out.chunk(seg, j, PLAIN);
                    j += 1;
                    seg = j;
                    continue;
                }
                b'#' if matches!(b[j - 1], b' ' | b'\t' | b'\n' | b'\r') => {
                    self.out.chunk(seg, j, PLAIN);
                    let le = trim_cr(b, j, line_end(b, j));
                    self.comment(j, le);
                    j = le;
                    seg = j;
                    continue;
                }
                b'"' | b'\'' if matches!(prev, b'[' | b'{' | b',' | b':' | b'?') => {
                    self.out.chunk(seg, j, PLAIN);
                    j = self.quoted(j);
                    seg = j;
                    prev = c;
                    continue;
                }
                b'[' => stack.push(b']'),
                b'{' => stack.push(b'}'),
                b']' | b'}' => {
                    if stack.pop() != Some(c) {
                        self.err = true;
                    }
                    if stack.is_empty() {
                        self.out.chunk(seg, j + 1, PLAIN);
                        return j + 1;
                    }
                }
                _ => {}
            }
            if !matches!(c, b' ' | b'\t' | b'\r') {
                prev = c;
            }
            j += 1;
        }
        self.out.chunk(seg, b.len(), PLAIN);
        self.err = true;
        b.len()
    }

    /// A quoted scalar opening at `p` as one literal, across lines; an
    /// unterminated one is flagged and ends at its line end. Returns its
    /// end.
    fn quoted(&mut self, p: usize) -> usize {
        let b = self.b;
        let q = b[p];
        let off = if q == b'"' { self.off_dq } else { self.off_sq };
        // Once off, a scalar ends at its line end at the latest. The line end
        // is looked up only on failure, so a long line of closed scalars
        // stays linear.
        let limit = b.len();
        let mut k = p + 1;
        let mut end = None;
        while k < limit {
            let c = b[k];
            if off && c == b'\n' {
                break;
            }
            if q == b'"' && c == b'\\' {
                if off && b.get(k + 1) == Some(&b'\n') {
                    break;
                }
                k += 2;
                continue;
            }
            if c == q {
                if q == b'\'' && k + 1 < limit && b[k + 1] == b'\'' {
                    k += 2;
                    continue;
                }
                end = Some(k + 1);
                break;
            }
            k += 1;
        }
        let end = match end {
            Some(e) => e,
            None => {
                let le = trim_cr(b, p, line_end(b, p));
                self.err = true;
                if q == b'"' {
                    self.off_dq = true;
                } else {
                    self.off_sq = true;
                }
                le.max(p + 1)
            }
        };
        self.out.lit(p, end, TokenClass::Literal);
        end
    }
}

/// End of an anchor, alias-free tag or anchor property (`&a`, `!tag`,
/// `!!str`) starting at `p`.
fn prop_end(b: &[u8], p: usize, le: usize) -> usize {
    let mut q = p + 1;
    while q < le && !is_blank(b[q]) && !matches!(b[q], b',' | b'[' | b']' | b'{' | b'}') {
        q += 1;
    }
    q
}

/// End (exclusive) of a quoted scalar at `p` that closes before `le`.
fn single_line_quote_end(b: &[u8], p: usize, le: usize) -> Option<usize> {
    let q = b[p];
    let mut k = p + 1;
    while k < le {
        let c = b[k];
        if q == b'"' && c == b'\\' {
            k += 2;
            continue;
        }
        if c == q {
            if q == b'\'' && k + 1 < le && b[k + 1] == b'\'' {
                k += 2;
                continue;
            }
            return Some(k + 1);
        }
        k += 1;
    }
    None
}
