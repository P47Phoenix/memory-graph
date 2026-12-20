//! CSS and SCSS extractor: a token-stream scanner, not a parser.
//!
//! Two extractors share one scanner: [`CssExtractor`] (language `css`,
//! extension `css`) and [`ScssExtractor`] (language `scss`, extension
//! `scss`; `//` line comments, `$variables`, `@mixin`, `@function`,
//! `%placeholders` and `#{...}` interpolation). Both names are the ones
//! these files had before there was an extractor.
//!
//! Tokens come from the shared tokenizer (`/* */` comments, and `//` in
//! SCSS only, so `url(http://x)` is not a comment in CSS; `-` inside names,
//! so `font-family` and `btn-primary` are one identifier each), except for
//! three forms this crate lexes itself and emits as one Literal each: a
//! quoted string (`"..."` or `'...'`), the body of an unquoted `url(...)`,
//! so a `//`, quote or brace in a URL never reads as code, and an escape
//! outside a string (`\:` in `.sm\:flex`), so an escaped quote or brace in a
//! selector never opens a string or a block.
//!
//! | CSS / SCSS | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|
//! | a style rule `sel { }` (nested rules too) | Other | `rule` | the selector as written, whitespace runs collapsed to one space |
//! | a custom property `--name: v` | Variable | `custom_property` | `--name` |
//! | `@media`, `@supports`, `@container`, `@layer`, `@document`, `@scope`, `@starting-style` blocks | Module | the at-keyword, `-` as `_` (`media`, `starting_style`, ...) | the whole prelude (`@media (max-width: 600px)`) |
//! | `@keyframes name` (and vendor-prefixed) | Other | `keyframes` | the rest of the prelude (`name`, `#{$name}`) |
//! | `@font-face` | Other | `font_face` | `@font-face` |
//! | SCSS `$name: v` | Variable | `variable` | `$name` |
//! | SCSS `@mixin name` | Function | `mixin` | `name` |
//! | SCSS `@function name` | Function | `function` | `name` |
//! | SCSS `%name { }` | Other | `placeholder` | `%name` |
//!
//! A block's span runs from its first token through its closing `}`; a
//! property's from its name through the last token of its value (before the
//! `;`). Rules inside `@media` and other blocks, and SCSS nested rules
//! (`&:hover`), nest. Other at-rule blocks (`@include x { }`, `@each`,
//! `@if`, `@page`, ...) are not symbols, but what they contain is scanned;
//! the inside of `@keyframes` and `@font-face` is not. Declarations
//! (`color: red`) are not symbols.
//!
//! Limits, so a minified file stays linear and bounded: at most
//! [`MAX_SYMBOLS`] symbols per file (later ones are dropped, tokens are
//! complete), names cut to [`MAX_NAME_CHARS`] characters, and blocks nested
//! more than [`MAX_DEPTH`] deep are not scanned.
//!
//! Names are the source text of their tokens without comments (`a /* c */
//! b` is `a b`).
//!
//! A file with unbalanced brackets, an unterminated comment or an
//! unterminated string (a line break inside quotes) is flagged `has_errors`
//! and gets tokens only. Known edges: a stray backtick (not CSS) is read by
//! the shared tokenizer as a string to the next backtick or the end of its
//! gap, which can hide braces and flag the file; an escape of a line break
//! outside a string (`\` at a line end) is one literal holding the line
//! break.
use graph_core::scan::{code_close_table, code_index, span_between};
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, Span, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

/// CSS: `.css`, language `css`.
pub struct CssExtractor;

/// SCSS: `.scss`, language `scss`.
pub struct ScssExtractor;

/// Tokenizer dialect for CSS between strings and URLs: no `//` comments,
/// `-` inside names.
pub const CSS_TOKENIZER: TokenizerOptions = TokenizerOptions {
    single_quote_strings: true,
    no_line_slash_comments: true,
    hyphen_idents: true,
    ..TokenizerOptions::DEFAULT
};

/// Tokenizer dialect for SCSS between strings and URLs: `//` comments kept.
pub const SCSS_TOKENIZER: TokenizerOptions = TokenizerOptions {
    single_quote_strings: true,
    hyphen_idents: true,
    ..TokenizerOptions::DEFAULT
};

/// Most symbols kept per file.
pub const MAX_SYMBOLS: usize = 10_000;
/// Longest symbol name kept, in characters.
pub const MAX_NAME_CHARS: usize = 256;
/// Deepest block nesting that is scanned.
pub const MAX_DEPTH: usize = 64;

fn version(lang: &str) -> String {
    format!("{lang}-scan-1+tok{TOKENIZER_VERSION}")
}

impl Extractor for CssExtractor {
    fn language(&self) -> &str {
        "css"
    }

    fn extensions(&self) -> &[&str] {
        &["css"]
    }

    fn version(&self) -> String {
        version("css")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source, false)
    }
}

impl Extractor for ScssExtractor {
    fn language(&self) -> &str {
        "scss"
    }

    fn extensions(&self) -> &[&str] {
        &["scss"]
    }

    fn version(&self) -> String {
        version("scss")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source, true)
    }
}

/// Tokens, symbols and the error flag for one CSS (`scss == false`) or
/// SCSS source.
pub fn extract(source: &str, scss: bool) -> Extraction {
    let (tokens, lex_error) = tokenize(source, scss);
    let code = code_index(&tokens, &[TokenClass::Comment]);
    let has_errors = lex_error || !balanced(&tokens, &code);
    let symbols = if has_errors {
        Vec::new()
    } else {
        let mut s = Scanner {
            src: source,
            tokens: &tokens,
            code: &code,
            closes: code_close_table(&tokens, &code),
            scss,
            out: Vec::new(),
        };
        s.block(0, code.len(), 0);
        s.out
    };
    Extraction {
        symbols,
        tokens,
        has_errors,
    }
}

// ---------------------------------------------------------------------------
// Lexing
// ---------------------------------------------------------------------------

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

/// The shared tokenizer between strings and URL bodies, which are lexed
/// here. Returns the tokens and whether a string or comment was left
/// unterminated.
fn tokenize(src: &str, scss: bool) -> (Vec<TokenDecl>, bool) {
    let opts = if scss { SCSS_TOKENIZER } else { CSS_TOKENIZER };
    let (regions, error) = literal_regions(src, scss);
    let mut out = Vec::new();
    let mut pos = Pos {
        src,
        i: 0,
        line: 1,
        col: 1,
    };
    let mut gap_start = 0;
    for (a, b) in regions
        .into_iter()
        .chain(std::iter::once((src.len(), src.len())))
    {
        if gap_start < a {
            let (bl, bc) = (pos.line, pos.col);
            for mut t in tokenize_with(&src[gap_start..a], opts) {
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
                class: TokenClass::Literal,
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
    (out, error)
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

fn ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c >= 0x80
}

/// Byte ranges of strings and unquoted URL bodies outside comments, in
/// order, and whether a string or comment was unterminated.
fn literal_regions(src: &str, scss: bool) -> (Vec<(usize, usize)>, bool) {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut error = false;
    // Interpolations are not looked for before this byte (see `string_end`).
    let mut off_until = 0;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => match find(b, i + 2, b"*/") {
                Some(e) => i = e + 2,
                None => {
                    error = true;
                    i = b.len();
                }
            },
            b'/' if scss && b.get(i + 1) == Some(&b'/') => {
                i = b[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(b.len(), |p| i + p);
            }
            // An escape outside a string (`.sm\:flex`, `.content-\[\'\'\]`):
            // the escaped character is never a quote, brace or comment.
            b'\\' => {
                let end = i + 1 + src[i + 1..].chars().next().map_or(0, char::len_utf8);
                out.push((i, end));
                i = end;
            }
            q @ (b'"' | b'\'') => {
                let (end, ok) = string_end(b, i, q, scss, &mut off_until);
                error |= !ok;
                out.push((i, end));
                i = end;
            }
            b'u' | b'U' if (i == 0 || !ident_byte(b[i - 1])) && is_url(b, i) => {
                match url_body(b, i + 4) {
                    Some((s, e)) => {
                        out.push((s, e));
                        i = e;
                    }
                    None => i += 4,
                }
            }
            _ => i += 1,
        }
    }
    (out, error)
}

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    b.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

/// End (exclusive) of the string opening at `b[i] == q`, and whether it
/// closed. A line break ends it unclosed (a backslash before one continues
/// it). In SCSS a `#{...}` on the same line may hold quotes; after one `#{`
/// finds no `}` before its line break (at byte `*off_until`), later `#{`
/// before that line break are plain text, so a long line stays linear.
fn string_end(b: &[u8], i: usize, q: u8, scss: bool, off_until: &mut usize) -> (usize, bool) {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            c if c == q => return (j + 1, true),
            b'\n' => return (j, false),
            b'#' if scss && j >= *off_until && b.get(j + 1) == Some(&b'{') => {
                let mut depth = 0usize;
                let mut k = j + 1;
                let mut close = None;
                while k < b.len() && b[k] != b'\n' {
                    match b[k] {
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(k);
                                break;
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }
                match close {
                    Some(k) => j = k + 1,
                    None => {
                        *off_until = k;
                        j += 1;
                    }
                }
            }
            _ => j += 1,
        }
    }
    (b.len(), false)
}

/// Whether `b[i..]` starts with `url(` in any case.
fn is_url(b: &[u8], i: usize) -> bool {
    b.get(i..i + 4)
        .is_some_and(|w| w.eq_ignore_ascii_case(b"url("))
}

/// The body of an unquoted URL whose `(` ends just before `from`: from the
/// first non-blank byte to before the closing `)` or trailing blanks.
/// `None` for a quoted or empty URL, or one with no `)` on its line.
fn url_body(b: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut s = from;
    while b.get(s).is_some_and(|c| matches!(c, b' ' | b'\t')) {
        s += 1;
    }
    let mut e = s;
    while e < b.len() {
        match b[e] {
            b'\\' => e += 2,
            b')' | b' ' | b'\t' => break,
            b'"' | b'\'' | b'(' | b'\n' | b'\r' => return None,
            _ => e += 1,
        }
    }
    let e = e.min(b.len());
    let mut k = e;
    while b.get(k).is_some_and(|c| matches!(c, b' ' | b'\t')) {
        k += 1;
    }
    (e > s && b.get(k) == Some(&b')')).then_some((s, e))
}

/// Whether `( [ {` and `) ] }` pair up among the code tokens.
fn balanced(tokens: &[TokenDecl], code: &[usize]) -> bool {
    let mut stack = Vec::new();
    for &i in code {
        match tokens[i].text.as_str() {
            "(" => stack.push(")"),
            "[" => stack.push("]"),
            "{" => stack.push("}"),
            t @ (")" | "]" | "}") if stack.pop() != Some(t) => return false,
            _ => {}
        }
    }
    stack.is_empty()
}

// ---------------------------------------------------------------------------
// Symbols
// ---------------------------------------------------------------------------

struct Scanner<'a> {
    src: &'a str,
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    closes: Vec<Option<usize>>,
    scss: bool,
    out: Vec<SymbolDecl>,
}

/// How a statement ends.
enum End {
    /// At the `;` at this code position.
    Semi(usize),
    /// At the block opening `{` at this code position.
    Block(usize),
    /// At the end of the enclosing block.
    Hi,
}

/// At-rules whose block groups rules: Module symbols named by the prelude.
const GROUPING: &[&str] = &[
    "media",
    "supports",
    "container",
    "layer",
    "document",
    "scope",
    "starting-style",
];

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    fn start(&self, c: usize) -> usize {
        self.tok(c).span.start as usize
    }

    /// The first code position at or after `c` whose token starts at or
    /// after byte `at`.
    fn pos_at(&self, mut c: usize, hi: usize, at: usize) -> usize {
        while c < hi && self.start(c) < at {
            c += 1;
        }
        c
    }

    /// The identifier-like run of bytes starting at byte `at`: its end.
    fn ident_end(&self, at: usize) -> usize {
        let b = self.src.as_bytes();
        let mut e = at;
        while e < b.len() && ident_byte(b[e]) {
            e += 1;
        }
        e
    }

    /// A `{` that opens an SCSS interpolation (`#{`).
    fn interpolation(&self, c: usize) -> bool {
        self.scss
            && c > 0
            && self.text(c) == "{"
            && self.text(c - 1) == "#"
            && self.tok(c - 1).span.end == self.tok(c).span.start
    }

    fn end_of(&self, c: usize, hi: usize) -> End {
        let mut p = c;
        while p < hi {
            match self.text(p) {
                ";" => return End::Semi(p),
                "{" if !self.interpolation(p) => return End::Block(p),
                _ => {}
            }
            p = match self.closes[p].filter(|&cl| cl < hi) {
                Some(cl) => cl + 1,
                None => p + 1,
            };
        }
        End::Hi
    }

    /// Last code position of a value starting at `v` (after the `:` at
    /// `v - 1`): the token before the `;`, or before `hi`.
    fn value_end(&self, v: usize, hi: usize) -> usize {
        let mut last = v - 1;
        let mut p = v;
        while p < hi && self.text(p) != ";" {
            last = self.closes[p].filter(|&cl| cl < hi).unwrap_or(p);
            p = last + 1;
        }
        last
    }

    fn emit(&mut self, name: &str, kind: SymbolKind, lk: &str, first: usize, last: usize) {
        if self.out.len() >= MAX_SYMBOLS || name.is_empty() {
            return;
        }
        let span = span_between(&self.tok(first).span, &self.tok(last).span);
        let name = match name.char_indices().nth(MAX_NAME_CHARS) {
            Some((i, _)) => &name[..i],
            None => name,
        };
        self.out
            .push(SymbolDecl::new(name, kind, Some(lk.to_string()), span));
    }

    /// The source text of code positions `first..=last` without comments,
    /// each run of whitespace or comments between tokens as one space.
    fn prelude(&self, first: usize, last: usize) -> String {
        let mut out = String::new();
        let mut chars = 0;
        for p in first..=last {
            if chars > MAX_NAME_CHARS {
                break;
            }
            let t = self.tok(p);
            if p > first && self.tok(p - 1).span.end < t.span.start {
                out.push(' ');
                chars += 1;
            }
            out.push_str(&t.text);
            chars += t.text.chars().count();
        }
        out
    }

    /// A property whose name starts at code position `c` with `prefix`
    /// (`--` or `$`) and is followed by `:`: the name and the `:` position.
    fn property(&self, c: usize, hi: usize, prefix: &str) -> Option<(String, usize)> {
        let at = self.start(c);
        let rest = &self.src[at..];
        if !rest.starts_with(prefix) {
            return None;
        }
        let name_end = self.ident_end(at + prefix.len());
        if name_end == at + prefix.len() {
            return None;
        }
        let colon = self.pos_at(c, hi, name_end);
        (colon < hi && self.text(colon) == ":" && self.tok(colon - 1).span.end as usize == name_end)
            .then(|| (self.src[at..name_end].to_string(), colon))
    }

    /// Statements in code positions `[lo, hi)`.
    fn block(&mut self, lo: usize, hi: usize, depth: usize) {
        let mut c = lo;
        while c < hi && self.out.len() < MAX_SYMBOLS {
            if self.text(c) == ";" {
                c += 1;
                continue;
            }
            let prop = self
                .property(c, hi, "--")
                .map(|p| (p, SymbolKind::Variable, "custom_property"))
                .or_else(|| {
                    self.scss
                        .then(|| self.property(c, hi, "$"))
                        .flatten()
                        .map(|p| (p, SymbolKind::Variable, "variable"))
                });
            if let Some(((name, colon), kind, lk)) = prop {
                let last = self.value_end(colon + 1, hi);
                self.emit(&name, kind, lk, c, last);
                c = last + 1;
                continue;
            }
            let end = self.end_of(c, hi);
            let at_rule = self.text(c) == "@";
            match end {
                End::Semi(p) => c = p + 1,
                End::Hi => c = hi,
                End::Block(open) => {
                    let close = self.closes[open].unwrap_or(hi.saturating_sub(1));
                    let scan_inside = if at_rule {
                        self.at_rule(c, open, close)
                    } else {
                        if open > c && self.text(open - 1) != ":" {
                            let name = self.prelude(c, open - 1);
                            let lk = if self.scss && name.starts_with('%') {
                                "placeholder"
                            } else {
                                "rule"
                            };
                            self.emit(&name, SymbolKind::Other, lk, c, close);
                        }
                        true
                    };
                    if scan_inside && depth < MAX_DEPTH {
                        self.block(open + 1, close, depth + 1);
                    }
                    c = close + 1;
                }
            }
        }
    }

    /// An at-rule with a block: emits its symbol, if any, and says whether
    /// its block is scanned.
    fn at_rule(&mut self, c: usize, open: usize, close: usize) -> bool {
        let kw_start = self.start(c) + 1;
        let kw_end = self.ident_end(kw_start);
        let keyword = self.src[kw_start..kw_end].to_ascii_lowercase();
        // `@-webkit-keyframes` is `keyframes`.
        let bare = match keyword.strip_prefix('-') {
            Some(v) => v.split_once('-').map_or(v, |(_, k)| k),
            None => keyword.as_str(),
        };
        let name_after = || -> String {
            let k = self.pos_at(c, open, kw_end);
            if k >= open {
                return String::new();
            }
            let t = self.tok(k);
            let at = self.start(k);
            self.src[at..self.ident_end(at).max(t.span.end as usize)].to_string()
        };
        if GROUPING.contains(&bare) {
            let name = self.prelude(c, open - 1);
            self.emit(&name, SymbolKind::Module, &bare.replace('-', "_"), c, close);
            return true;
        }
        match bare {
            "keyframes" => {
                // The rest of the prelude: `fade-in`, `"x"`, `#{$name}`.
                let k = self.pos_at(c, open, kw_end);
                let name = if k < open {
                    self.prelude(k, open - 1)
                } else {
                    String::new()
                };
                self.emit(&name, SymbolKind::Other, "keyframes", c, close);
                false
            }
            "font-face" => {
                self.emit("@font-face", SymbolKind::Other, "font_face", c, close);
                false
            }
            "mixin" | "function" if self.scss => {
                let name = name_after();
                self.emit(&name, SymbolKind::Function, bare, c, close);
                true
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests;
