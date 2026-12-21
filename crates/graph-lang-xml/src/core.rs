//! The shared core: tokens emitted a piece at a time in source order, and
//! symbols as ranges of those tokens, so no token crosses a symbol boundary.
//! (The design of `graph-lang-config`'s core, with run-time `lang_kind`s
//! and names given at close; each scanner crate keeps its own copy so it
//! depends on `graph-core` only.)
use graph_core::scan::span_between;
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Extraction, Span, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

use crate::{MAX_DATA_SYMBOLS, MAX_DEEP_SYMBOLS, MAX_NAME_CHARS, MAX_SYMBOLS};

/// Whether a symbol at `level` may be added to a file holding `count`:
/// structural symbols (MSBuild targets and properties, Maven dependencies,
/// ...) up to [`MAX_SYMBOLS`]; other elements up to [`MAX_DATA_SYMBOLS`];
/// either at level 3 or deeper only below [`MAX_DEEP_SYMBOLS`].
pub(crate) fn within_caps(level: usize, count: usize, structural: bool) -> bool {
    count < MAX_SYMBOLS
        && (structural || count < MAX_DATA_SYMBOLS)
        && (level < 3 || count < MAX_DEEP_SYMBOLS)
}

/// `name` with runs of whitespace collapsed to one space, trimmed, and cut
/// to [`MAX_NAME_CHARS`] characters.
pub(crate) fn clean_name(name: &str) -> String {
    let mut out = String::new();
    for (n, word) in name
        .split(|c: char| c.is_whitespace() || c == '\u{feff}')
        .filter(|w| !w.is_empty())
        .enumerate()
    {
        if n > 0 {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() > 4 * MAX_NAME_CHARS {
            break;
        }
    }
    match out.char_indices().nth(MAX_NAME_CHARS) {
        Some((i, _)) => out.truncate(i),
        None => {}
    }
    out.truncate(out.trim_end().len());
    out
}

/// A symbol whose start is known and whose end (and maybe name) comes later.
struct Pending {
    name: String,
    kind: SymbolKind,
    lang_kind: String,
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

    /// The tokenizer `opts` over `src[a..b]` in one go (line breaks inside).
    pub fn piece(&mut self, a: usize, b: usize, opts: TokenizerOptions) {
        debug_assert!(a >= self.at, "piece {a}..{b} behind the cursor {}", self.at);
        if a >= b || a < self.at {
            return;
        }
        self.advance(a);
        let (bl, bc) = (self.line, self.col);
        for mut t in tokenize_with(&self.src[a..b], opts) {
            shift(&mut t.span, a as u32, bl, bc);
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
    /// exist). An empty `name` reserves the slot for a name given at close
    /// ([`Out::rename`]). `None` when [`within_caps`] says no.
    pub fn open(
        &mut self,
        name: &str,
        kind: SymbolKind,
        lang_kind: &str,
        first: usize,
        level: usize,
        structural: bool,
    ) -> Option<usize> {
        if first >= self.tokens.len() || !within_caps(level, self.pending.len(), structural) {
            return None;
        }
        self.pending.push(Pending {
            name: clean_name(name),
            kind,
            lang_kind: clean_name(lang_kind),
            first,
            last: None,
        });
        Some(self.pending.len() - 1)
    }

    /// Names symbol `slot`.
    pub fn rename(&mut self, slot: Option<usize>, name: &str) {
        if let Some(p) = slot.and_then(|s| self.pending.get_mut(s)) {
            p.name = clean_name(name);
        }
    }

    /// Closes symbol `slot` at token `last`.
    pub fn close_at(&mut self, slot: Option<usize>, last: usize) {
        if let Some(p) = slot.and_then(|s| self.pending.get_mut(s)) {
            p.last = Some(last.max(p.first));
        }
    }

    pub fn finish(self, has_errors: bool) -> Extraction {
        let tokens = self.tokens;
        let symbols = if has_errors || tokens.is_empty() {
            Vec::new()
        } else {
            self.pending
                .into_iter()
                .filter(|p| !p.name.is_empty())
                .filter_map(|p| {
                    let last = p.last?.min(tokens.len() - 1);
                    Some(SymbolDecl::new(
                        p.name,
                        p.kind,
                        Some(p.lang_kind),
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
