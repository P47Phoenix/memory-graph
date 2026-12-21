//! Config and data formats: YAML, JSON (and JSON with comments, JSON5),
//! TOML and INI. Line and token scanners, not parsers.
//!
//! Five extractors share one core (tokens chunk by chunk, symbols as
//! contiguous token ranges, the caps below):
//!
//! | Extractor | language | extensions |
//! |---|---|---|
//! | [`YamlExtractor`] | `yaml` | `yaml`, `yml` |
//! | [`JsonExtractor`] | `json` | `json`, `jsonc` |
//! | [`Json5Extractor`] | `json5` | `json5` |
//! | [`TomlExtractor`] | `toml` | `toml` |
//! | [`IniExtractor`] | `ini` | `ini`, `cfg` |
//!
//! `yaml`, `json`, `json5`, `toml` and `ini` are the names those files had
//! before there was an extractor (`.yml` was already `yaml`), so existing
//! `language=` filters keep working; `.jsonc` files move from language
//! `jsonc` to `json`, and `.cfg` files from `cfg` to `ini`, on re-index.
//! `.conf` is not claimed: nginx, Apache, redis and many other `.conf`
//! files are not INI.
//!
//! | Format | Symbol | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|---|
//! | YAML | a block-mapping key | Variable | `key` | the key as written, without quotes |
//! | JSON, JSON5 | an object member | Variable | `key` | the key without its quotes (JSON5: or the bare name) |
//! | TOML | `[table]` | Module | `table` | the dotted path as written (`tool.poetry`) |
//! | TOML | `[[array.of.tables]]` | Module | `array_table` | the dotted path as written |
//! | TOML | `key = value` | Variable | `key` | the key as written, dotted keys whole (`a.b`) |
//! | INI | `[section]` | Module | `section` | the text between the brackets |
//! | INI | `key = value`, `key: value` | Variable | `key` | the text before the first `=` or `:` |
//!
//! Spans: a key runs from its first token through the last token of its
//! value (for a YAML key, through its whole block: the more-indented lines
//! below it, or a sequence at its own indentation); a TOML table or INI
//! section runs from its `[` to the last token before the next header, so
//! its keys nest inside it. A key's name with surrounding whitespace is
//! trimmed; a whole quoted key (`"a b"`) loses its quotes. Trailing
//! comments are not part of a span.
//!
//! Depth: YAML and JSON keys are symbols down to [`MAX_DEPTH`] levels (a
//! top-level key is level 1). A sequence or array is not a symbol, but it
//! takes one level: the keys of a mapping in a sequence are one level
//! deeper than the sequence. So in a GitHub workflow `jobs`, `jobs.build`
//! and `jobs.build.steps` are symbols and the keys of each step are not;
//! in an Ansible playbook (a top-level sequence of plays) each play's
//! `hosts` and `tasks` are level 2. TOML and INI have two levels (table or
//! section, then key); inline tables, arrays and dotted keys are not
//! expanded.
//!
//! Caps, so a large data file stays bounded while config files keep every
//! symbol: level 1 and 2 symbols (YAML / JSON keys at depth 1-2, TOML and
//! INI tables, sections and keys) are kept up to [`MAX_SYMBOLS`] per file;
//! a level 3 key is kept only while the file has fewer than
//! [`MAX_DEEP_SYMBOLS`] symbols so far, in document order. Later symbols are
//! dropped (a dropped key's tokens stay inside its parent; tokens are
//! complete). Names are cut to [`MAX_NAME_CHARS`] characters.
//!
//! Tokens: JSON keeps the shared default tokenizer's tokens for the whole
//! file, exactly what `.json` files had before; JSON5 uses it with `'...'`
//! strings, so a `.json5` file's single-quoted strings become one literal
//! each. YAML, TOML and INI are tokenized here a piece at a time, so
//! no token crosses a line (except a TOML multi-line string or a YAML
//! quoted scalar, which are one literal each) and no stray quote or `/*`
//! in a value runs on through the file: comments (`#` in YAML and TOML,
//! full-line `;` and `#` in INI) and quoted strings are one token each,
//! and the rest goes through the default tokenizer without `//` and `/* */`
//! comments (so `http://x` is a URL, not a comment), with `-` inside names
//! in TOML (`serde-json`).
//!
//! Errors (`has_errors`, tokens only): YAML on a tab in the indentation of
//! a content line, an unterminated quoted scalar or an unclosed or
//! mismatched flow collection; JSON on unbalanced brackets, an unterminated
//! string or block comment, or (plain JSON) a line break inside a string
//! (JSON5: a single-quoted string continued over a line break with `\`,
//! which the shared tokenizer does not lex as one string);
//! TOML on unbalanced brackets or an unterminated string. INI never sets
//! it: any text is a valid INI file.
use graph_core::scan::span_between;
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, Span, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

mod ini;
mod json;
mod toml;
mod yaml;

/// YAML: `.yaml`, `.yml`, language `yaml`.
pub struct YamlExtractor;

/// JSON: `.json`, `.jsonc` (comments and trailing commas are accepted in
/// both, as in `tsconfig.json` and VS Code settings), language `json`.
pub struct JsonExtractor;

/// JSON5: `.json5`, language `json5` (single-quoted strings, bare keys).
pub struct Json5Extractor;

/// TOML: `.toml`, language `toml`.
pub struct TomlExtractor;

/// INI: `.ini`, `.cfg` (Python `setup.cfg`, `tox`/`flake8` style), language
/// `ini`.
pub struct IniExtractor;

/// Deepest YAML / JSON key level that is a symbol (a top-level key is 1).
pub const MAX_DEPTH: usize = 3;

/// Most symbols kept per file (any level). Large real config files stay
/// below it: a Helm `values.yaml` of 6,500 lines has about 1,250 symbols, an
/// OpenStack `parameters.yaml` about 1,600.
pub const MAX_SYMBOLS: usize = 5_000;

/// Level 3 keys are kept only while a file has fewer symbols than this.
/// Data files (npm registry mocks, `package-lock.json`) repeat thousands of
/// level 3 keys such as `version` and `integrity`; their level 1 and 2 keys
/// are still kept, up to [`MAX_SYMBOLS`].
pub const MAX_DEEP_SYMBOLS: usize = 2_000;

/// Whether a symbol at `level` may be added to a file holding `count`.
pub(crate) fn within_caps(level: usize, count: usize) -> bool {
    count < MAX_SYMBOLS && (level < 3 || count < MAX_DEEP_SYMBOLS)
}

/// Longest symbol name kept, in characters.
pub const MAX_NAME_CHARS: usize = 256;

/// Tokenizer dialect for YAML and INI text outside comments and quotes:
/// the default without `//` and `/* */` comments.
pub const PLAIN_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Tokenizer dialect for TOML outside comments and strings: as
/// [`PLAIN_TOKENIZER`], with `-` inside names (`serde-json`).
pub const TOML_TOKENIZER: TokenizerOptions = TokenizerOptions {
    hyphen_idents: true,
    ..PLAIN_TOKENIZER
};

/// Tokenizer dialect for JSON5: the default with `'...'` strings.
pub const JSON5_TOKENIZER: TokenizerOptions = TokenizerOptions {
    single_quote_strings: true,
    ..TokenizerOptions::DEFAULT
};

fn version(lang: &str) -> String {
    format!("{lang}-scan-1+tok{TOKENIZER_VERSION}")
}

impl Extractor for YamlExtractor {
    fn language(&self) -> &str {
        "yaml"
    }

    fn extensions(&self) -> &[&str] {
        &["yaml", "yml"]
    }

    fn version(&self) -> String {
        version("yaml")
    }

    fn extract(&self, source: &str) -> Extraction {
        yaml::extract(source)
    }
}

impl Extractor for JsonExtractor {
    fn language(&self) -> &str {
        "json"
    }

    fn extensions(&self) -> &[&str] {
        &["json", "jsonc"]
    }

    fn version(&self) -> String {
        version("json")
    }

    fn extract(&self, source: &str) -> Extraction {
        json::extract(source, false)
    }
}

impl Extractor for Json5Extractor {
    fn language(&self) -> &str {
        "json5"
    }

    fn extensions(&self) -> &[&str] {
        &["json5"]
    }

    fn version(&self) -> String {
        version("json5")
    }

    fn extract(&self, source: &str) -> Extraction {
        json::extract(source, true)
    }
}

impl Extractor for TomlExtractor {
    fn language(&self) -> &str {
        "toml"
    }

    fn extensions(&self) -> &[&str] {
        &["toml"]
    }

    fn version(&self) -> String {
        version("toml")
    }

    fn extract(&self, source: &str) -> Extraction {
        toml::extract(source)
    }
}

impl Extractor for IniExtractor {
    fn language(&self) -> &str {
        "ini"
    }

    fn extensions(&self) -> &[&str] {
        &["ini", "cfg"]
    }

    fn version(&self) -> String {
        // Not `ini-scan`: examples/toy-extractor uses that for the same
        // language, and switching between the two must re-extract.
        format!("ini-config-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        ini::extract(source)
    }
}

// ---------------------------------------------------------------------------
// Shared core
// ---------------------------------------------------------------------------

/// `name` trimmed and cut to [`MAX_NAME_CHARS`] characters.
pub(crate) fn cap(name: &str) -> String {
    let name = name.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    match name.char_indices().nth(MAX_NAME_CHARS) {
        Some((i, _)) => name[..i].to_string(),
        None => name.to_string(),
    }
}

/// `text` without its surrounding quotes when it is one quoted string
/// (`"a b"` or `'a b'`), else `text`.
pub(crate) fn unquote(text: &str) -> &str {
    let t = text.trim_matches(|c: char| c == ' ' || c == '\t');
    let b = t.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        let inner = &t[1..t.len() - 1];
        // `"a" . "b"` is a dotted key, not one quoted string.
        if !inner.contains(b[0] as char) || (b[0] == b'"' && only_escaped_quotes(inner)) {
            return inner;
        }
    }
    t
}

fn only_escaped_quotes(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return false,
            _ => i += 1,
        }
    }
    true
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

/// A symbol whose start is known and whose end comes later.
struct Pending {
    name: String,
    kind: SymbolKind,
    lang_kind: &'static str,
    first: usize,
    last: Option<usize>,
}

/// Tokens emitted in source order, a piece at a time, with symbols as
/// ranges of them: a symbol starts at a token and ends at a later one, so
/// no token can cross its boundary.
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
        if a >= b || a < self.at {
            return;
        }
        self.advance(a);
        let (bl, bc) = (self.line, self.col);
        for mut t in tokenize_with(&self.src[a..b], opts) {
            shift(&mut t.span, a as u32, bl, bc);
            self.last_val = Some(self.tokens.len());
            self.tokens.push(t);
        }
    }

    /// One token of class `class` for `src[a..b]`.
    pub fn lit(&mut self, a: usize, b: usize, class: TokenClass) {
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

    pub fn finish(self, has_errors: bool) -> Extraction {
        let tokens = self.tokens;
        let symbols = if has_errors {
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

#[cfg(test)]
mod tests;
