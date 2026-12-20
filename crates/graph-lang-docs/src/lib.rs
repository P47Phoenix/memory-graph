//! Documentation formats: Markdown, reStructuredText and AsciiDoc. Line
//! scanners, not parsers.
//!
//! Three extractors share one core: [`MarkdownExtractor`] (language `md`,
//! extensions `md`, `markdown`, `mdx`), [`RstExtractor`] (language `rst`,
//! extension `rst`) and [`AsciiDocExtractor`] (language `adoc`, extensions
//! `adoc`, `asciidoc`). `md`, `rst` and `adoc` are the names those files
//! had before there was an extractor, so existing `language=` filters keep
//! working; `.markdown` and `.mdx` files move from languages `markdown` and
//! `mdx` to `md`, and `.asciidoc` files from `asciidoc` to `adoc`, on
//! re-index.
//!
//! Each format's line scanner finds its headings (and, for rst, hyperlink
//! targets); the shared core turns them into symbols:
//!
//! | Format | Symbol | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|---|
//! | Markdown | ATX (`#`..`######`) and setext (`===` / `---`) headings | Module | `h1`..`h6` | the heading text as written, without the `#`s, closing `#`s or underline |
//! | rst | section titles (underline, or overline and underline) | Module | `section` | the title text |
//! | rst | `.. _label:` hyperlink targets | Other | `target` | `label` |
//! | AsciiDoc | `=`..`======` (and Markdown-style `#`) headings, and two-line titles (`=`, `-`, `~`, `^`, `+` underlines: levels 1 to 5) | Module | `h1`..`h6` (the number of markers: `= Title` is `h1`, `== Section` is `h2`) | the heading text |
//!
//! A heading's span runs from its first character (the `#`, the first
//! character of a setext or rst title, or an rst overline) to the last token
//! before the next heading of the same or a higher level, so sections nest.
//! rst levels follow the order in which adornment styles are first used, as
//! in docutils. A target's span is its line. Names longer than
//! [`MAX_NAME_CHARS`] characters are cut there.
//!
//! Tokens come from the shared default tokenizer, as before there was an
//! extractor, but each section is tokenized on its own: the tokenizer reads
//! an unmatched `"` or backtick, or a `/*` in a glob, as running to the end
//! of the file, and a token must never cross the start or end of a symbol.
//! A file without headings (or, in rst, targets) gets exactly the tokens it
//! had. The formats never
//! set `has_errors`: any text is a valid document.
use graph_core::scan::span_between;
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, Span, SymbolDecl, SymbolKind, TokenDecl};

mod asciidoc;
mod markdown;
mod rst;

/// Markdown: `.md`, `.markdown`, `.mdx`, language `md`.
pub struct MarkdownExtractor;

/// reStructuredText: `.rst`, language `rst`.
pub struct RstExtractor;

/// AsciiDoc: `.adoc`, `.asciidoc`, language `adoc`.
pub struct AsciiDocExtractor;

/// Longest symbol name kept, in characters.
pub const MAX_NAME_CHARS: usize = 256;

fn version(lang: &str) -> String {
    format!("{lang}-scan-1+tok{TOKENIZER_VERSION}")
}

impl Extractor for MarkdownExtractor {
    fn language(&self) -> &str {
        "md"
    }

    fn extensions(&self) -> &[&str] {
        &["md", "markdown", "mdx"]
    }

    fn version(&self) -> String {
        version("md")
    }

    fn extract(&self, source: &str) -> Extraction {
        build(source, markdown::heads(source))
    }
}

impl Extractor for RstExtractor {
    fn language(&self) -> &str {
        "rst"
    }

    fn extensions(&self) -> &[&str] {
        &["rst"]
    }

    fn version(&self) -> String {
        version("rst")
    }

    fn extract(&self, source: &str) -> Extraction {
        build(source, rst::heads(source))
    }
}

impl Extractor for AsciiDocExtractor {
    fn language(&self) -> &str {
        "adoc"
    }

    fn extensions(&self) -> &[&str] {
        &["adoc", "asciidoc"]
    }

    fn version(&self) -> String {
        version("adoc")
    }

    fn extract(&self, source: &str) -> Extraction {
        build(source, asciidoc::heads(source))
    }
}

// ---------------------------------------------------------------------------
// Lines
// ---------------------------------------------------------------------------

/// One source line: `start..end` is its text without the line break (and
/// without a trailing `\r`, and without a BOM on the first line).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Line {
    pub start: usize,
    pub end: usize,
}

impl Line {
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }
}

/// Every line of `src`, in order.
pub(crate) fn lines(src: &str) -> Vec<Line> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut start = if src.starts_with('\u{feff}') { 3 } else { 0 };
    let mut i = start;
    while i <= b.len() {
        if i == b.len() || b[i] == b'\n' {
            let mut end = i;
            if end > start && b[end - 1] == b'\r' {
                end -= 1;
            }
            if i < b.len() || start < b.len() {
                out.push(Line { start, end });
            }
            start = i + 1;
        }
        i += 1;
    }
    out
}

/// Leading indentation of `text` in columns (a tab counts 4) and in bytes.
pub(crate) fn indent(text: &str) -> (usize, usize) {
    let mut cols = 0;
    let mut bytes = 0;
    for c in text.bytes() {
        match c {
            b' ' => cols += 1,
            b'\t' => cols += 4 - cols % 4,
            _ => break,
        }
        bytes += 1;
    }
    (cols, bytes)
}

/// `name` cut to [`MAX_NAME_CHARS`] characters.
pub(crate) fn cap(name: &str) -> String {
    match name.char_indices().nth(MAX_NAME_CHARS) {
        Some((i, _)) => name[..i].to_string(),
        None => name.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Symbols from heads
// ---------------------------------------------------------------------------

/// A symbol a line scanner found, in source order.
#[derive(Debug)]
pub(crate) struct Head {
    /// Byte offset of its first character.
    pub start: usize,
    /// Section level (1 is the outermost): the span runs to the next head
    /// of the same or a lower level. `None`: a one-line symbol ending at
    /// `line_end`.
    pub level: Option<usize>,
    pub line_end: usize,
    pub name: String,
    pub kind: SymbolKind,
    pub lang_kind: String,
    /// More places to split tokenization at, inside the symbol (an rst
    /// title line between adornments a quote character would swallow).
    pub inner_cuts: Vec<usize>,
}

/// Tokens and symbols for `src` given its heads (sorted by `start`).
pub(crate) fn build(src: &str, heads: Vec<Head>) -> Extraction {
    // Cut points: every head's start, and a one-line head's end, so no token
    // crosses the boundary of a symbol.
    let mut cuts: Vec<usize> = Vec::with_capacity(heads.len() + 1);
    for h in &heads {
        cuts.push(h.start);
        if h.level.is_none() {
            cuts.push(h.line_end);
        }
        cuts.extend_from_slice(&h.inner_cuts);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let tokens = tokenize_chunks(src, &cuts);
    let first_at = |pos: usize| tokens.partition_point(|t| (t.span.start as usize) < pos);
    // The token a head starts at: the first one in its chunk (none means the
    // head is not kept: nothing but text the tokenizer skips).
    let mut kept: Vec<(usize, &Head)> = Vec::with_capacity(heads.len());
    for h in &heads {
        let i = first_at(h.start);
        let chunk_end = cuts
            .get(cuts.partition_point(|&c| c <= h.start))
            .copied()
            .unwrap_or(src.len());
        if tokens
            .get(i)
            .is_some_and(|t| (t.span.start as usize) < chunk_end)
        {
            kept.push((i, h));
        }
    }
    // The last token that starts before `pos`.
    let last_before = |pos: usize| first_at(pos).saturating_sub(1);
    let mut out: Vec<Option<SymbolDecl>> = (0..kept.len()).map(|_| None).collect();
    let emit = |out: &mut Vec<Option<SymbolDecl>>, k: usize, first: usize, last: usize| {
        let h = kept[k].1;
        let span: Span = span_between(&tokens[first].span, &tokens[last.max(first)].span);
        out[k] = Some(SymbolDecl::new(
            h.name.clone(),
            h.kind,
            Some(h.lang_kind.clone()),
            span,
        ));
    };
    // Open sections: (index in `kept`, level).
    let mut open: Vec<(usize, usize)> = Vec::new();
    for k in 0..kept.len() {
        let (first, h) = kept[k];
        match h.level {
            None => emit(&mut out, k, first, last_before(h.line_end)),
            Some(level) => {
                while let Some(&(o, l)) = open.last() {
                    if l < level {
                        break;
                    }
                    open.pop();
                    emit(&mut out, o, kept[o].0, last_before(h.start));
                }
                open.push((k, level));
            }
        }
    }
    let end = tokens.len().saturating_sub(1);
    for (o, _) in open {
        emit(&mut out, o, kept[o].0, end);
    }
    Extraction {
        symbols: out.into_iter().flatten().collect(),
        tokens,
        has_errors: false,
    }
}

/// The default tokenizer over each chunk between `cuts` (sorted byte
/// offsets), with spans in whole-source coordinates.
fn tokenize_chunks(src: &str, cuts: &[usize]) -> Vec<TokenDecl> {
    if cuts.is_empty() {
        return tokenize_with(src, TokenizerOptions::DEFAULT);
    }
    let mut out = Vec::new();
    let mut pos = Pos {
        src,
        i: 0,
        line: 1,
        col: 1,
    };
    let mut from = 0;
    for &to in cuts.iter().chain(std::iter::once(&src.len())) {
        if to <= from {
            continue;
        }
        let (bl, bc) = (pos.line, pos.col);
        for mut t in tokenize_with(&src[from..to], TokenizerOptions::DEFAULT) {
            shift(&mut t.span, from as u32, bl, bc);
            out.push(t);
        }
        pos.advance(to);
        from = to;
    }
    out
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

#[cfg(test)]
mod tests;
