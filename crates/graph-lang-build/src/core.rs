//! The shared core: tokens emitted a piece at a time in source order, and
//! symbols as ranges of those tokens, so no token crosses a symbol boundary.
//! (The same design as `graph-lang-config`'s; each scanner crate keeps its
//! own copy so it depends on `graph-core` only.)
use graph_core::scan::span_between;
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Extraction, Span, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

/// Most symbols kept per file (any level).
pub const MAX_SYMBOLS: usize = 5_000;

/// Symbols at level 3 and deeper are kept only while a file has fewer
/// symbols than this (Dockerfile: a stage is level 1 and its `ARG`s level 2;
/// Makefile symbols are all level 1, so this never applies there).
pub const MAX_DEEP_SYMBOLS: usize = 2_000;

/// Longest symbol name kept, in characters.
pub const MAX_NAME_CHARS: usize = 256;

/// Whether a symbol at `level` may be added to a file holding `count`.
pub(crate) fn within_caps(level: usize, count: usize) -> bool {
    count < MAX_SYMBOLS && (level < 3 || count < MAX_DEEP_SYMBOLS)
}

/// Tokenizer dialect for code and text: the default without `//` and
/// `/* */` comments (so `http://x` and `/usr/*` are not comments).
pub const PLAIN_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// `name` trimmed of whitespace (and BOMs) and cut to [`MAX_NAME_CHARS`].
pub(crate) fn cap(name: &str) -> String {
    let name = name.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    match name.char_indices().nth(MAX_NAME_CHARS) {
        Some((i, _)) => name[..i].to_string(),
        None => name.to_string(),
    }
}

/// End (exclusive) of the line holding `i`: the `\n`, or the end of `b`.
pub(crate) fn line_end(b: &[u8], i: usize) -> usize {
    b.get(i..)
        .and_then(|r| r.iter().position(|&c| c == b'\n'))
        .map_or(b.len(), |p| i + p)
}

/// `e` moved back over one `\r` (a CRLF line's text end).
pub(crate) fn trim_cr(b: &[u8], start: usize, e: usize) -> usize {
    if e > start && b[e - 1] == b'\r' {
        e - 1
    } else {
        e
    }
}

/// `i` moved forward over ASCII spaces and tabs, up to `end`.
pub(crate) fn skip_blank(b: &[u8], mut i: usize, end: usize) -> usize {
    while i < end && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    i
}

/// `e` moved back over ASCII spaces, tabs and `\r`, down to `start`.
pub(crate) fn trim_blank_end(b: &[u8], start: usize, mut e: usize) -> usize {
    while e > start && matches!(b[e - 1], b' ' | b'\t' | b'\r') {
        e -= 1;
    }
    e
}

/// A symbol whose start is known and whose end comes later.
struct Pending {
    name: String,
    kind: SymbolKind,
    lang_kind: &'static str,
    first: usize,
    last: Option<usize>,
}

pub(crate) struct Out<'a> {
    src: &'a str,
    pub tokens: Vec<TokenDecl>,
    /// Line/column tracker: `at` is the byte the counters describe.
    at: usize,
    line: u32,
    col: u32,
    /// Index of the last token that is not a comment.
    pub last_val: Option<usize>,
    pending: Vec<Pending>,
}

impl<'a> Out<'a> {
    pub fn new(src: &'a str) -> Self {
        Out {
            src,
            tokens: Vec::new(),
            at: 0,
            line: 1,
            col: 1,
            last_val: None,
            pending: Vec::new(),
        }
    }

    /// Moves the line/column counters to byte `to` (columns in Unicode
    /// scalar values, a BOM not counted, as in the shared tokenizer).
    fn advance(&mut self, to: usize) {
        if to <= self.at {
            return;
        }
        for c in self.src[self.at..to].chars() {
            if c == '\n' {
                self.line += 1;
                self.col = 1;
            } else if c != '\u{feff}' {
                self.col += 1;
            }
        }
        self.at = to;
    }

    /// The tokenizer `opts` over `src[a..b]`, one line at a time.
    pub fn chunk(&mut self, a: usize, b: usize, opts: TokenizerOptions) {
        let bytes = self.src.as_bytes();
        let mut from = a;
        while from < b {
            let to = bytes[from..b]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(b, |p| from + p);
            self.piece(from, to, opts);
            from = to + 1;
        }
    }

    fn piece(&mut self, a: usize, b: usize, opts: TokenizerOptions) {
        debug_assert!(a >= self.at, "piece {a}..{b} behind the cursor {}", self.at);
        if a >= b || a < self.at {
            return;
        }
        self.advance(a);
        let (bl, bc) = (self.line, self.col);
        for mut t in tokenize_with(&self.src[a..b], opts) {
            shift(&mut t.span, a as u32, bl, bc);
            if t.class != TokenClass::Comment {
                self.last_val = Some(self.tokens.len());
            }
            self.tokens.push(t);
        }
    }

    /// One token of class `class` for `src[a..b]`.
    pub fn lit(&mut self, a: usize, b: usize, class: TokenClass) {
        debug_assert!(a >= self.at, "lit {a}..{b} behind the cursor {}", self.at);
        if a >= b || a < self.at {
            return;
        }
        self.advance(a);
        let (sl, sc) = (self.line, self.col);
        self.advance(b);
        if class != TokenClass::Comment {
            self.last_val = Some(self.tokens.len());
        }
        self.tokens.push(TokenDecl {
            text: self.src[a..b].to_string(),
            class,
            span: Span {
                start: a as u32,
                end: b as u32,
                start_line: sl,
                start_col: sc,
                end_line: self.line,
                end_col: self.col,
            },
        });
    }

    /// Opens a symbol at `level` starting at token `first` (which must
    /// exist). `None` when the name is empty or [`within_caps`] says no.
    pub fn open(
        &mut self,
        name: &str,
        kind: SymbolKind,
        lang_kind: &'static str,
        first: usize,
        level: usize,
    ) -> Option<usize> {
        let name = cap(name);
        if name.is_empty() || first >= self.tokens.len() || !within_caps(level, self.pending.len())
        {
            return None;
        }
        self.pending.push(Pending {
            name,
            kind,
            lang_kind,
            first,
            last: None,
        });
        Some(self.pending.len() - 1)
    }

    /// Closes symbol `slot` at the last non-comment token so far.
    pub fn close(&mut self, slot: Option<usize>) {
        self.close_at(slot, self.last_val);
    }

    /// Closes symbol `slot` at token `last`.
    pub fn close_at(&mut self, slot: Option<usize>, last: Option<usize>) {
        if let Some(p) = slot.and_then(|s| self.pending.get_mut(s)) {
            p.last = Some(last.unwrap_or(p.first).max(p.first));
        }
    }

    /// The tokens from index `*from` on that lie inside bytes `a..b`, as
    /// (first, last) indices; `*from` moves past them, so callers asking
    /// for ranges in source order scan each token once.
    pub fn range(&self, from: &mut usize, a: usize, b: usize) -> Option<(usize, usize)> {
        let t = &self.tokens;
        while *from < t.len() && (t[*from].span.start as usize) < a {
            *from += 1;
        }
        let first = *from;
        let mut last = None;
        while *from < t.len() && t[*from].span.end as usize <= b {
            last = Some(*from);
            *from += 1;
        }
        last.map(|l| (first, l))
    }

    /// Classes token `i` as a keyword.
    pub fn keyword(&mut self, i: usize) {
        if let Some(t) = self.tokens.get_mut(i) {
            if t.class == TokenClass::Identifier {
                t.class = TokenClass::Keyword;
            }
        }
    }

    pub fn finish(self, has_errors: bool) -> Extraction {
        let tokens = self.tokens;
        let symbols = if has_errors || tokens.is_empty() {
            Vec::new()
        } else {
            self.pending
                .into_iter()
                .filter_map(|p| {
                    let last = p.last?.min(tokens.len() - 1);
                    Some(SymbolDecl::new(
                        p.name,
                        p.kind,
                        Some(p.lang_kind.to_string()),
                        span_between(&tokens[p.first].span, &tokens[last].span),
                    ))
                })
                .collect()
        };
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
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
