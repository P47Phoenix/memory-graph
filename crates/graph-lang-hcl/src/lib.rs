//! Terraform and HCL extractor: a token-stream scanner, not a parser.
//!
//! Two extractors share one scanner: [`TerraformExtractor`] (language `tf`,
//! extensions `tf` and `tfvars`; `tf` is the language name `.tf` files had
//! before there was an extractor, so existing `language=tf` filters keep
//! working, while `.tfvars` files move from language `tfvars` to `tf` on
//! re-index, so a `tfvars` filter stops matching) and [`HclExtractor`] (language `hcl`, extension `hcl`: Terragrunt,
//! Packer, Nomad, Consul, `.tftest.hcl`, ...).
//!
//! Tokens come from the shared tokenizer (`#`, `//` and `/* */` comments,
//! identifiers may contain `-`), except for two forms this crate lexes itself
//! and emits as one Literal each: a quoted template `"..."`, whole even when
//! an interpolation `${...}` or directive `%{...}` inside it holds quotes or
//! braces (`"${lookup(var.m, "k")}"`), and a heredoc `<<EOF ... EOF` /
//! `<<-EOF ... EOF` from the `<<` through its closing delimiter, so a shell
//! or JSON body never reads as code. A block label (`"aws_s3_bucket"`) with
//! no escapes or interpolation is three tokens instead: `"`, the label as an
//! Identifier, `"`, so a search for the bare name finds it.
//!
//! | HCL | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|
//! | `resource "t" "n" { }` | Variable | `resource` | `t.n` |
//! | `data "t" "n" { }` | Variable | `data` | `t.n` |
//! | `module "n" { }` | Module | `module` | `n` |
//! | `variable "n" { }` | Variable | `variable` | `n` |
//! | `output "n" { }` | Other | `output` | `n` |
//! | `provider "n" { }` | Other | `provider` | `n` |
//! | a key in `locals { }` | Variable | `local` | the key |
//! | any other top-level block (`terraform`, `source "a" "b"`, `job "x"`, ...) | Other | the block type | labels joined with `.`, or the block type |
//! | a labeled nested block (`dynamic "ingress"`, `provisioner "local-exec"`) | Other | the block type | labels joined with `.` |
//! | a top-level attribute (`.tfvars`, Terragrunt `.hcl`) | Variable | `attribute` | the key |
//!
//! A block's span runs from its type through its closing `}`; an attribute's
//! from its key through the last token of its value (the value ends at the
//! first line break outside brackets). Nested blocks without labels
//! (`lifecycle`, `ingress`) are not symbols, but labeled blocks inside them
//! are found. Blocks nested more than 64 deep are not scanned.
//!
//! A file with unbalanced brackets or an unterminated string or heredoc is
//! flagged `has_errors` and gets tokens only (as Python does). Strings nested
//! inside interpolations more than 32 deep (`"${"${"${...}"}"}"`) are not
//! lexed and also flag `has_errors`, even in an otherwise valid file.
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, Span, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

/// Terraform: `.tf` and `.tfvars`, language `tf`.
pub struct TerraformExtractor;

/// Other HCL files: `.hcl`, language `hcl`.
pub struct HclExtractor;

/// Tokenizer dialect for the code between strings and heredocs: `#`
/// comments added to the default `//` and `/* */`, and `-` inside names.
pub const HCL_TOKENIZER: TokenizerOptions = TokenizerOptions {
    hash_comments: true,
    hyphen_idents: true,
    ..TokenizerOptions::DEFAULT
};

/// Words classed `keyword` (HCL has no reserved words; these are its
/// literal values and the `for` expression words).
const KEYWORDS: &[&str] = &["true", "false", "null", "for", "in", "if"];

fn version(lang: &str) -> String {
    format!("{lang}-scan-1+tok{TOKENIZER_VERSION}")
}

impl Extractor for TerraformExtractor {
    fn language(&self) -> &str {
        "tf"
    }

    fn extensions(&self) -> &[&str] {
        &["tf", "tfvars"]
    }

    fn version(&self) -> String {
        version("hcl-tf")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source)
    }
}

impl Extractor for HclExtractor {
    fn language(&self) -> &str {
        "hcl"
    }

    fn extensions(&self) -> &[&str] {
        &["hcl"]
    }

    fn version(&self) -> String {
        version("hcl")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source)
    }
}

/// Tokens, symbols and the error flag for one HCL source.
pub fn extract(source: &str) -> Extraction {
    let (tokens, lex_error) = tokenize(source);
    let code = code_index(&tokens, SKIP);
    let has_errors = lex_error || !balanced(&tokens, &code);
    let (symbols, labels) = if has_errors {
        (Vec::new(), Vec::new())
    } else {
        let mut s = Scanner {
            tokens: &tokens,
            code: &code,
            closes: code_close_table(&tokens, &code),
            out: Vec::new(),
            labels: Vec::new(),
        };
        s.body(0, code.len(), Ctx::Top, 0);
        (s.out, s.labels)
    };
    let mut tokens = split_labels(tokens, labels);
    mark_keywords(&mut tokens, KEYWORDS, |t, i| {
        let adjacent = |a: &TokenDecl, b: &TokenDecl| a.span.end == b.span.start;
        (i > 0 && matches!(t[i - 1].text.as_str(), "." | "\"") && adjacent(&t[i - 1], &t[i]))
            || t[i + 1..]
                .iter()
                .find(|x| x.class != TokenClass::Comment)
                .is_some_and(|x| x.text == "=")
    });
    Extraction {
        symbols,
        tokens,
        has_errors,
    }
}

const SKIP: &[TokenClass] = &[TokenClass::Comment];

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

/// HCL tokens: the shared tokenizer between strings and heredocs, which are
/// lexed here. Returns the tokens and whether a string, interpolation or
/// heredoc was left unterminated.
fn tokenize(src: &str) -> (Vec<TokenDecl>, bool) {
    let (regions, error) = literal_regions(src);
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
            for mut t in tokenize_with(&src[gap_start..a], HCL_TOKENIZER) {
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

/// Byte ranges of quoted templates and heredocs outside comments, in order,
/// and whether any was unterminated.
fn literal_regions(src: &str) -> (Vec<(usize, usize)>, bool) {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut error = false;
    // After one interpolation or heredoc fails to close, later ones are not
    // looked for (the file is flagged anyway), so lexing stays linear.
    let mut off = Off::default();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'#' => i = line_end(b, i),
            b'/' if b.get(i + 1) == Some(&b'/') => i = line_end(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = find(b, i + 2, b"*/").map_or(b.len(), |e| e + 2);
            }
            b'"' => {
                let (end, ok) = quoted(b, i, 0, &mut off);
                error |= !ok;
                out.push((i, end));
                i = end;
            }
            b'<' if !off.heredoc && b.get(i + 1) == Some(&b'<') => match heredoc(b, i) {
                Some(Ok(end)) => {
                    out.push((i, end));
                    i = end;
                }
                Some(Err(())) => {
                    error = true;
                    off.heredoc = true;
                    i += 2;
                }
                None => i += 2,
            },
            _ => i += 1,
        }
    }
    (out, error)
}

fn line_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |p| i + p)
}

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    b.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

/// Forms no longer looked for after one of them failed to close.
#[derive(Default)]
struct Off {
    interpolation: bool,
    heredoc: bool,
}

/// Deepest string-in-interpolation nesting lexed as one template.
const MAX_TEMPLATE_DEPTH: usize = 32;

/// End (exclusive) of the quoted template opening at `b[i] == '"'`, and
/// whether it closed. Outside an interpolation a template never spans lines:
/// an unterminated one ends before its line break.
fn quoted(b: &[u8], i: usize, depth: usize, off: &mut Off) -> (usize, bool) {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return (j + 1, true),
            b'\n' => return (j, false),
            // `$${` and `%%{` are escapes for a literal `${` / `%{`.
            b'$' | b'%' if b.get(j + 1) == Some(&b[j]) && b.get(j + 2) == Some(&b'{') => j += 3,
            b'$' | b'%' if !off.interpolation && b.get(j + 1) == Some(&b'{') => {
                match interpolation(b, j + 2, depth, off) {
                    Some(end) => j = end,
                    // An interpolation that never closes: the template ends
                    // at its line break, as if the `${` were text.
                    None => {
                        off.interpolation = true;
                        return (line_end(b, j), false);
                    }
                }
            }
            _ => j += 1,
        }
    }
    (b.len().min(j), false)
}

/// End (exclusive, after the `}`) of an interpolation whose body starts at
/// `j`, or `None` if it does not close.
fn interpolation(b: &[u8], mut j: usize, depth: usize, off: &mut Off) -> Option<usize> {
    if depth >= MAX_TEMPLATE_DEPTH {
        return None;
    }
    let mut braces = 0usize;
    while j < b.len() {
        match b[j] {
            b'{' => braces += 1,
            b'}' if braces == 0 => return Some(j + 1),
            b'}' => braces -= 1,
            b'"' => {
                let (end, ok) = quoted(b, j, depth + 1, off);
                if !ok {
                    return None;
                }
                j = end;
                continue;
            }
            _ => {}
        }
        j += 1;
    }
    None
}

/// A heredoc opening at `b[i..]` (`<<ID` or `<<-ID`, then the line end):
/// `Some(Ok(end))` with `end` just after the closing delimiter, `Some(Err)`
/// when the delimiter never comes, `None` when this `<<` is not a heredoc.
fn heredoc(b: &[u8], i: usize) -> Option<Result<usize, ()>> {
    let mut j = i + 2;
    if b.get(j) == Some(&b'-') {
        j += 1;
    }
    let id_start = j;
    if !b
        .get(j)
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
    {
        return None;
    }
    while b
        .get(j)
        .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        j += 1;
    }
    let id = &b[id_start..j];
    let nl = line_end(b, j);
    if nl == b.len() || !b[j..nl].iter().all(|c| matches!(c, b' ' | b'\t' | b'\r')) {
        return None;
    }
    let mut line = nl + 1;
    while line < b.len() {
        let e = line_end(b, line);
        let text = &b[line..e];
        let lead = text
            .iter()
            .take_while(|c| matches!(c, b' ' | b'\t'))
            .count();
        let rest = &text[lead..];
        let trail = rest
            .iter()
            .rev()
            .take_while(|c| matches!(c, b' ' | b'\t' | b'\r'))
            .count();
        if &rest[..rest.len() - trail] == id {
            return Some(Ok(line + lead + id.len()));
        }
        line = e + 1;
    }
    Some(Err(()))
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

/// Replaces each label Literal (token index, ascending) with `"`, the label
/// as an Identifier, and `"`.
fn split_labels(tokens: Vec<TokenDecl>, labels: Vec<usize>) -> Vec<TokenDecl> {
    if labels.is_empty() {
        return tokens;
    }
    let mut out = Vec::with_capacity(tokens.len() + 2 * labels.len());
    let mut next = labels.into_iter().peekable();
    for (i, t) in tokens.into_iter().enumerate() {
        if next.peek() != Some(&i) {
            out.push(t);
            continue;
        }
        next.next();
        // A simple label is on one line (no escapes, line breaks or
        // interpolation), so only its columns need counting.
        let s = t.span;
        let piece = |a: u32, b: u32, text: &str, class| TokenDecl {
            text: text.to_string(),
            class,
            span: Span {
                start: s.start + a,
                end: s.start + b,
                start_line: s.start_line,
                start_col: s.start_col + char_count(&t.text, a),
                end_line: s.start_line,
                end_col: s.start_col + char_count(&t.text, b),
            },
        };
        let n = t.text.len() as u32;
        out.push(piece(0, 1, "\"", TokenClass::Punctuation));
        out.push(piece(
            1,
            n - 1,
            &t.text[1..t.text.len() - 1],
            TokenClass::Identifier,
        ));
        out.push(piece(n - 1, n, "\"", TokenClass::Punctuation));
    }
    out
}

fn char_count(s: &str, upto: u32) -> u32 {
    // A BOM is not a column, as in the shared tokenizer.
    s[..upto as usize]
        .chars()
        .filter(|&c| c != '\u{feff}')
        .count() as u32
}

/// Whether a Literal is a label that can be split: `"x"` with a non-empty
/// body holding no escape, interpolation, directive or line break.
fn simple_label(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.is_empty()
        && !inner.contains(['\\', '\n', '\r', '"'])
        && !inner.contains("${")
        && !inner.contains("%{"))
    .then_some(inner)
}

// ---------------------------------------------------------------------------
// Symbols
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    Top,
    Locals,
    Nested,
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    closes: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    /// Token indices of block labels to split.
    labels: Vec<usize>,
}

/// Deepest block nesting that is scanned.
const MAX_DEPTH: usize = 64;

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    fn is_ident(&self, c: usize) -> bool {
        self.tok(c).class == TokenClass::Identifier
    }

    fn emit(&mut self, name: String, kind: SymbolKind, lk: &str, first: usize, last: usize) {
        let span = span_between(&self.tok(first).span, &self.tok(last).span);
        self.out.push(SymbolDecl {
            owner: None,
            name,
            kind,
            lang_kind: Some(lk.to_string()),
            span,
        });
    }

    /// Last code position of an attribute value starting at `v`: the token
    /// before the first line break outside brackets, capped at `hi - 1`.
    fn value_end(&self, v: usize, hi: usize) -> usize {
        let mut p = v;
        loop {
            if let Some(cl) = self.closes[p].filter(|&cl| cl < hi) {
                p = cl;
            }
            if p + 1 >= hi || self.tok(p + 1).span.start_line > self.tok(p).span.end_line {
                return p;
            }
            p += 1;
        }
    }

    /// Blocks and attributes in code positions `[lo, hi)`.
    fn body(&mut self, lo: usize, hi: usize, ctx: Ctx, depth: usize) {
        let mut c = lo;
        while c < hi {
            if self.is_ident(c) {
                let mut k = c + 1;
                let mut labels = Vec::new();
                while k < hi
                    && (self.is_ident(k)
                        || (self.tok(k).class == TokenClass::Literal
                            && self.text(k).starts_with('"')))
                {
                    labels.push(k);
                    k += 1;
                }
                if k < hi && self.text(k) == "{" {
                    if let Some(close) = self.closes[k].filter(|&cl| cl < hi) {
                        self.block(c, &labels, k, close, ctx, depth);
                        c = close + 1;
                        continue;
                    }
                }
                if labels.is_empty() && k < hi && self.text(k) == "=" {
                    let last = if k + 1 < hi {
                        self.value_end(k + 1, hi)
                    } else {
                        k
                    };
                    let name = self.text(c).to_string();
                    match ctx {
                        Ctx::Locals => self.emit(name, SymbolKind::Variable, "local", c, last),
                        Ctx::Top => self.emit(name, SymbolKind::Variable, "attribute", c, last),
                        Ctx::Nested => {}
                    }
                    c = last + 1;
                    continue;
                }
                // Every start inside the run reaches the same `k`, so none
                // is a block; only the run's last word can be a key (`=`).
                // Skipping keeps a long run of words linear.
                if k > c + 1 {
                    c = if k < hi && self.text(k) == "=" {
                        k - 1
                    } else {
                        k
                    };
                    continue;
                }
            }
            c = match self.closes[c].filter(|&cl| cl < hi) {
                Some(cl) => cl + 1,
                None => c + 1,
            };
        }
    }

    fn block(
        &mut self,
        c: usize,
        labels: &[usize],
        open: usize,
        close: usize,
        ctx: Ctx,
        depth: usize,
    ) {
        let ty = self.text(c).to_string();
        let names: Vec<String> = labels
            .iter()
            .map(|&l| {
                let t = self.text(l);
                simple_label(t).unwrap_or(t).to_string()
            })
            .collect();
        for &l in labels {
            if simple_label(self.text(l)).is_some() {
                self.labels.push(self.code[l]);
            }
        }
        if ctx == Ctx::Top || !labels.is_empty() {
            let name = if names.is_empty() {
                ty.clone()
            } else {
                names.join(".")
            };
            let kind = match (ctx, ty.as_str()) {
                (Ctx::Top, "resource" | "data" | "variable") => SymbolKind::Variable,
                (Ctx::Top, "module") => SymbolKind::Module,
                _ => SymbolKind::Other,
            };
            self.emit(name, kind, &ty, c, close);
        }
        if depth < MAX_DEPTH {
            let inner = if ctx == Ctx::Top && ty == "locals" {
                Ctx::Locals
            } else {
                Ctx::Nested
            };
            self.body(open + 1, close, inner, depth + 1);
        }
    }
}

#[cfg(test)]
mod tests;
