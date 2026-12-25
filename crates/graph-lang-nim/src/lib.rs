//! Nim extractor (`.nim`, `.nims`, `.nimble`): a token-stream scanner over
//! lines and their indentation, not a parser.
//!
//! Tokens come from the shared tokenizer, except comments, strings,
//! characters and numbers, which [`lex`] finds first. Declarations are found
//! at module level:
//!
//! | Nim | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `proc` / `func` / `iterator` / `converter` / `template` / `macro` (forward declarations too) | Function | the keyword |
//! | `method` | Method | `method` |
//! | a routine in a `concept` body | Method | the keyword |
//! | `T = object` / `ref object` / `ptr object` | Type | `object` |
//! | `T = enum` / `tuple` / `concept` / `distinct U` | Type | the keyword |
//! | any other entry of a `type` section | Type | `type` |
//! | a field of an object or tuple (in `case`, `of` and `when` branches too, and the `case` field itself) | Variable | `field` |
//! | a value of an `enum` | Constant | `enum_value` |
//! | an entry of a `const` section | Constant | `const` |
//! | an entry of a `let` / `var` section | Variable | `let` / `var` |
//! | `task name, "...":` (NimScript, Nimble) | Function | `task` |
//!
//! A name is reported as written, without its `*` and backquotes
//! (`` `+`* `` is `+`, `` `[]=` `` is `[]=`). A routine whose first parameter
//! has a type declared in the file (`self: Foo`, `x: var Foo[T]`,
//! `T: typedesc[Foo]`) carries that type as its owner hint, and a `method`
//! any type, so `--grain class` rolls it up to the type.
//!
//! A declaration spans from its keyword (an entry of a section from its name,
//! also on the keyword's line) through the last token before the next line
//! that starts at or left of its line's first column outside brackets. With
//! several names (`a, b: int`) the last one spans the type and the others
//! their name only.
//!
//! The branches of a `when` at module level are module level. In any other
//! block there (`block:`, `if`, `static:`, `suite "x":`) routines and types
//! are found, but constants and variables are not: they are local. Bodies of
//! routines are not scanned. Unbalanced brackets do not set `has_errors` (an
//! unmatched one is ignored); an unterminated string or block comment does,
//! and the file then gets tokens only. A file for the `stdtmpl` source code
//! filter (`#? stdtmpl`) is text: it keeps the fallback tokens, no symbols.
//!
//! Known limits: names are compared as written, though Nim ignores case and
//! underscores after the first letter; `let (a, b) = f()` declares no
//! symbols; neither do routines made by a template or macro.
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use std::collections::HashSet;

pub mod lex;

pub struct NimExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` and `/*` not comments.
pub const NIM_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "proc",
    "func",
    "method",
    "iterator",
    "converter",
    "template",
    "macro",
    "object",
    "enum",
    "tuple",
    "concept",
    "distinct",
    "type",
    "field",
    "enum_value",
    "const",
    "let",
    "var",
    "task",
];

/// Nim's reserved words.
const KEYWORDS: &[&str] = &[
    "addr",
    "and",
    "as",
    "asm",
    "bind",
    "block",
    "break",
    "case",
    "cast",
    "concept",
    "const",
    "continue",
    "converter",
    "defer",
    "discard",
    "distinct",
    "div",
    "do",
    "elif",
    "else",
    "end",
    "enum",
    "except",
    "export",
    "finally",
    "for",
    "from",
    "func",
    "if",
    "import",
    "in",
    "include",
    "interface",
    "is",
    "isnot",
    "iterator",
    "let",
    "macro",
    "method",
    "mixin",
    "mod",
    "nil",
    "not",
    "notin",
    "object",
    "of",
    "or",
    "out",
    "proc",
    "ptr",
    "raise",
    "ref",
    "return",
    "shl",
    "shr",
    "static",
    "template",
    "try",
    "tuple",
    "type",
    "using",
    "var",
    "when",
    "while",
    "xor",
    "yield",
];

/// The keywords that declare a routine.
const ROUTINES: &[&str] = &[
    "proc",
    "func",
    "method",
    "iterator",
    "converter",
    "template",
    "macro",
];

impl Extractor for NimExtractor {
    fn language(&self) -> &str {
        "nim"
    }

    fn extensions(&self) -> &[&str] {
        &["nim", "nims", "nimble"]
    }

    fn version(&self) -> String {
        format!("nim-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        if lex::is_template(source) {
            return Extraction {
                symbols: Vec::new(),
                tokens,
                has_errors,
            };
        }
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        // A word right after `.` or a backquote is a name.
        mark_keywords(&mut tokens, KEYWORDS, |t, i| {
            i > 0
                && matches!(t[i - 1].text.as_str(), "." | "`")
                && t[i - 1].span.end == t[i].span.start
                && !(t[i - 1].text == "." && i > 1 && t[i - 2].text == ".")
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// Symbols in Nim tokens (as produced by [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let closes = code_close_table(tokens, &code);
    let toks: Vec<&TokenDecl> = code.iter().map(|&i| &tokens[i]).collect();
    let mut s = Scanner {
        lines: lines(&toks, &closes),
        toks,
        closes,
        out: Vec::new(),
    };
    s.module();
    s.finish()
}

/// A line of code: it starts outside brackets.
struct Line {
    /// Code position of its first token.
    pos: usize,
    col: u32,
    /// Index of the first later line that starts at or left of it: the end
    /// (exclusive) of the block it heads.
    end: usize,
}

/// The lines of the file, in one pass. An unmatched bracket is ignored.
fn lines(toks: &[&TokenDecl], closes: &[Option<usize>]) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    // Lines whose block is still open, their columns increasing.
    let mut open: Vec<usize> = Vec::new();
    let mut c = 0;
    while c < toks.len() {
        let span = &toks[c].span;
        if c == 0 || span.start_line > toks[c - 1].span.end_line {
            let at = out.len();
            while let Some(&o) = open.last().filter(|&&o| out[o].col >= span.start_col) {
                out[o].end = at;
                open.pop();
            }
            open.push(at);
            out.push(Line {
                pos: c,
                col: span.start_col,
                end: usize::MAX,
            });
        }
        c = closes[c].unwrap_or(c) + 1;
    }
    let n = out.len();
    for l in &mut out {
        l.end = l.end.min(n);
    }
    out
}

/// What a line that declares nothing means for the lines nested in it.
struct Block {
    col: u32,
    /// Its variables are local: it is not (only) a `when`.
    local: bool,
}

struct Scanner<'a> {
    /// Code tokens (comments dropped).
    toks: Vec<&'a TokenDecl>,
    /// [`code_close_table`] of the code tokens.
    closes: Vec<Option<usize>>,
    lines: Vec<Line>,
    out: Vec<SymbolDecl>,
}

impl Scanner<'_> {
    /// The text at `c`, or `""` at or past `hi`.
    fn text(&self, c: usize, hi: usize) -> &str {
        if c < hi {
            &self.toks[c].text
        } else {
            ""
        }
    }

    /// Code position where line `i` starts, or the end of the file.
    fn line_pos(&self, i: usize) -> usize {
        self.lines.get(i).map_or(self.toks.len(), |l| l.pos)
    }

    /// The position after the bracket group or single token at `c`.
    fn skip(&self, c: usize, hi: usize) -> usize {
        self.closes[c].filter(|&x| x < hi).unwrap_or(c) + 1
    }

    /// The first position in `[c, hi)` outside brackets whose text is one of
    /// `want`.
    fn find(&self, mut c: usize, hi: usize, want: &[&str]) -> Option<usize> {
        while c < hi {
            if want.contains(&self.text(c, hi)) {
                return Some(c);
            }
            c = self.skip(c, hi);
        }
        None
    }

    /// The declared name at `k`, a word or a backquoted name (its tokens
    /// joined), and the position after it and its export marker `*`.
    fn name(&self, k: usize, hi: usize) -> Option<(String, usize)> {
        let t = self.toks.get(k).filter(|_| k < hi)?;
        let (name, mut next) = if t.text == "`" {
            let line = t.span.start_line;
            let mut c = k + 1;
            let mut name = String::new();
            while c < hi && self.toks[c].text != "`" {
                if self.toks[c].span.end_line != line {
                    return None;
                }
                name.push_str(&self.toks[c].text);
                c += 1;
            }
            if c >= hi || name.is_empty() {
                return None;
            }
            (name, c + 1)
        } else {
            if t.class != TokenClass::Identifier || KEYWORDS.contains(&t.text.as_str()) {
                return None;
            }
            (t.text.clone(), k + 1)
        };
        if self.text(next, hi) == "*" {
            next += 1;
        }
        Some((name, next))
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl::new(
            name,
            kind,
            Some(lang.to_string()),
            span_between(&self.toks[first].span, &self.toks[last].span),
        ));
    }

    /// The last position before `hi`, less a trailing `;`, at least `lo`.
    fn last(&self, lo: usize, hi: usize) -> usize {
        let mut e = hi - 1;
        while e > lo && self.toks[e].text == ";" {
            e -= 1;
        }
        e
    }

    /// Every declaration of the file, line by line.
    fn module(&mut self) {
        let mut blocks: Vec<Block> = Vec::new();
        let mut i = 0;
        while i < self.lines.len() {
            let Line { pos, col, end } = self.lines[i];
            // `else` continues the `when` at its column.
            let word = self.text(pos, self.toks.len());
            let branch = matches!(word, "elif" | "else");
            while blocks
                .last()
                .is_some_and(|b| b.col > col || (b.col == col && !branch))
            {
                blocks.pop();
            }
            let same = blocks.last().is_some_and(|b| b.col == col);
            let local = blocks.last().is_some_and(|b| b.local);
            let when = word == "when";
            if self.statement(i, local) {
                i = end;
                continue;
            }
            if !same {
                blocks.push(Block {
                    col,
                    local: local || !when,
                });
            }
            i += 1;
        }
    }

    /// Records what line `i` declares; `false` if it is no declaration (then
    /// the lines nested in it are read next). `local`: its variables are.
    fn statement(&mut self, i: usize, local: bool) -> bool {
        let line_end = self.line_pos(i + 1);
        let end = self.line_pos(self.lines[i].end);
        let mut p = self.lines[i].pos;
        loop {
            let word = self.text(p, line_end).to_string();
            match word.as_str() {
                w if ROUTINES.contains(&w) => return self.routine(p, end, false),
                "type" | "const" | "let" | "var" | "using" => {
                    if p + 1 >= line_end {
                        self.section(&word, i + 1, self.lines[i].end, local);
                        return true;
                    }
                    // `let a = 1; let b = 2`.
                    let stop = self.find(p + 1, line_end, &[";"]);
                    self.entry(&word, p + 1, stop.unwrap_or(end), local);
                    match stop {
                        Some(s) if s + 1 < line_end => p = s + 1,
                        _ => return true,
                    }
                }
                // `when x: proc f() = ...` on one line.
                "when" | "elif" | "else" | "of" => match self.find(p, line_end, &[":"]) {
                    Some(c) if c + 1 < line_end => p = c + 1,
                    _ => return false,
                },
                "task" if self.text(p + 2, line_end) == "," => {
                    let Some((name, _)) = self.name(p + 1, p + 2) else {
                        return false;
                    };
                    let last = self.last(p, end);
                    self.push(name, SymbolKind::Function, "task", p, last);
                    return true;
                }
                _ => return false,
            }
        }
    }

    /// The routine whose keyword is at `p` and whose block ends at `end`;
    /// `false` if it has no name (`proc (x: int) = ...`).
    fn routine(&mut self, p: usize, end: usize, member: bool) -> bool {
        let Some((name, mut k)) = self.name(p + 1, end) else {
            return false;
        };
        let word = self.text(p, end).to_string();
        let kind = if member || word == "method" {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        let last = self.last(p, end);
        self.push(name, kind, &word, p, last);
        // Generic parameters: `[T]`, `*[T: SomeInteger]`.
        if self.text(k, end) == "[" {
            k = self.skip(k, end);
        }
        if !member && self.text(k, end) == "(" {
            let owner = self.closes[k]
                .filter(|&x| x < end)
                .and_then(|x| self.receiver(k + 1, x));
            if let Some(s) = self.out.last_mut() {
                s.owner = owner;
            }
        }
        true
    }

    /// The type name of the first parameter in the list `[lo, hi)`: `Foo` for
    /// `a, b: var ref m.Foo[T]` and for `T: typedesc[Foo]`.
    fn receiver(&self, lo: usize, hi: usize) -> Option<String> {
        let (_, mut k) = self.names(lo, hi);
        if self.text(k, hi) != ":" {
            return None;
        }
        k += 1;
        while matches!(
            self.text(k, hi),
            "var" | "ref" | "ptr" | "sink" | "lent" | "out" | "type" | "static"
        ) {
            k += 1;
        }
        let mut hi = hi;
        if self.text(k, hi) == "typedesc" && self.text(k + 1, hi) == "[" {
            hi = self.closes[k + 1].filter(|&x| x < hi)?;
            k += 2;
        }
        while self.text(k + 1, hi) == "." && k + 2 < hi {
            k += 2;
        }
        let (name, next) = self.name(k, hi)?;
        matches!(self.text(next, hi), "" | "[" | "," | ";" | "=").then_some(name)
    }

    /// The entries of a section, one per line from line `j` to line `to` that
    /// is not nested in the one before.
    fn section(&mut self, word: &str, mut j: usize, to: usize, local: bool) {
        while j < to {
            let end = self.lines[j].end;
            self.entry(word, self.lines[j].pos, self.line_pos(end), local);
            j = end;
        }
    }

    /// The names of a comma-separated list at `p`, each with its first and
    /// last position (its `*` and pragma included), and the position after
    /// the list.
    fn names(&self, mut p: usize, hi: usize) -> (Vec<(String, usize, usize)>, usize) {
        let mut out = Vec::new();
        while let Some((name, mut next)) = self.name(p, hi) {
            if self.text(next, hi) == "{" {
                next = self.skip(next, hi);
            }
            out.push((name, p, next - 1));
            p = next;
            if self.text(next, hi) != "," {
                break;
            }
            p = next + 1;
        }
        (out, p)
    }

    /// One symbol per name; the last one runs to `last`.
    fn push_names(
        &mut self,
        names: Vec<(String, usize, usize)>,
        kind: SymbolKind,
        lang: &str,
        last: usize,
    ) {
        let n = names.len();
        for (i, (name, a, b)) in names.into_iter().enumerate() {
            // `_` discards.
            if name != "_" {
                self.push(name, kind, lang, a, if i + 1 == n { last } else { b });
            }
        }
    }

    /// One entry of a `type`, `const`, `let` or `var` section, `[p, hi)`.
    fn entry(&mut self, word: &str, p: usize, hi: usize, local: bool) {
        if p >= hi {
            return;
        }
        let kind = match word {
            "type" => return self.type_entry(p, hi),
            "const" => SymbolKind::Constant,
            "let" | "var" => SymbolKind::Variable,
            _ => return,
        };
        let (names, next) = self.names(p, hi);
        if !local && matches!(self.text(next, hi), "" | ":" | "=") {
            let last = self.last(p, hi);
            self.push_names(names, kind, word, last);
        }
    }

    /// `Name*[T] {.pragma.} = ...` in `[p, hi)`.
    fn type_entry(&mut self, p: usize, hi: usize) {
        let Some((name, mut k)) = self.name(p, hi) else {
            return;
        };
        while matches!(self.text(k, hi), "[" | "{") {
            k = self.skip(k, hi);
        }
        if !matches!(self.text(k, hi), "" | "=") {
            return;
        }
        k += 1;
        while matches!(self.text(k, hi), "ref" | "ptr") {
            k += 1;
        }
        let lang = match self.text(k, hi) {
            w @ ("object" | "enum" | "tuple" | "concept" | "distinct") => w.to_string(),
            _ => "type".to_string(),
        };
        let last = self.last(p, hi);
        self.push(name, SymbolKind::Type, &lang, p, last);
        match lang.as_str() {
            "object" => self.fields(k + 1, hi),
            "enum" => self.enum_values(k + 1, hi),
            "concept" => self.concept(k + 1, hi),
            "tuple" if self.text(k + 1, hi) == "[" => {
                if let Some(x) = self.closes[k + 1].filter(|&x| x < hi) {
                    self.tuple_fields(k + 2, x);
                }
            }
            "tuple" => self.fields(k + 1, hi),
            _ => {}
        }
    }

    /// Index of the first line that starts at or after `c`.
    fn line_from(&self, c: usize) -> usize {
        self.lines.partition_point(|l| l.pos < c)
    }

    /// The fields on the lines of an object or tuple body `[lo, hi)`.
    fn fields(&mut self, lo: usize, hi: usize) {
        let mut j = self.line_from(lo);
        while self.line_pos(j) < hi {
            let start = self.lines[j].pos;
            let mut line_end = self.line_pos(j + 1).min(hi);
            let mut p = start;
            let mut next = line_end;
            loop {
                match self.text(p, line_end) {
                    // The branch's fields may follow on its line, and its
                    // labels or condition go on after a `,` or an operator.
                    "of" | "when" | "elif" | "else" => {
                        let mut colon = self.find(p, line_end, &[":"]);
                        while colon.is_none()
                            && line_end < hi
                            && (self.text(line_end - 1, hi) == "," || self.operator(line_end - 1))
                        {
                            let more = line_end;
                            j += 1;
                            line_end = self.line_pos(j + 1).min(hi);
                            colon = self.find(more, line_end, &[":"]);
                        }
                        next = next.max(line_end);
                        match colon {
                            Some(c) => p = c + 1,
                            None => break,
                        }
                        continue;
                    }
                    "case" => p += 1,
                    _ => {}
                }
                let (names, k) = self.names(p, hi);
                // `a: int`, `a = 1`.
                if matches!(self.text(k, hi), ":" | "=") {
                    // Its type runs through the lines nested in it, but a
                    // `case` field heads a block of its own.
                    let own = self.line_from(k + 1);
                    let end = self.line_pos(self.lines[own - 1].end).min(hi);
                    let end = match self.find(k, end, &["of"]) {
                        Some(of) if p > start => of,
                        _ => end,
                    };
                    let last = self.last(k, end);
                    self.push_names(names, SymbolKind::Variable, "field", last);
                    next = next.max(end);
                    if self.text(end, line_end) == "of" {
                        p = end;
                        continue;
                    }
                } else {
                    // No line of the list is the start of another one.
                    next = next.max(k.min(hi));
                }
                break;
            }
            j = self.line_from(next);
        }
    }

    /// `a, b: int; c: T` in the brackets of a `tuple[...]`.
    fn tuple_fields(&mut self, mut p: usize, hi: usize) {
        while p < hi {
            let (names, k) = self.names(p, hi);
            let end = self.find(k, hi, &[",", ";"]).unwrap_or(hi);
            if self.text(k, hi) == ":" {
                self.push_names(names, SymbolKind::Variable, "field", end - 1);
            }
            p = end + 1;
        }
    }

    /// `a, b = 1` or one value per line, after an `enum`.
    fn enum_values(&mut self, lo: usize, hi: usize) {
        let mut p = lo;
        let mut j = self.line_from(lo + 1);
        while p < hi {
            // `a b c`: the commas are optional.
            if let Some((name, next)) = self.name(p, hi) {
                if self.name(next, hi).is_some() {
                    self.push(name, SymbolKind::Constant, "enum_value", p, next - 1);
                    p = next;
                    continue;
                }
            }
            // The value ends at a `,` or at the next line, unless its line
            // ends with an operator.
            let mut c = p;
            while c < hi && self.text(c, hi) != "," {
                while self.line_pos(j) < c {
                    j += 1;
                }
                if c > p && self.line_pos(j) == c && !self.operator(c - 1) {
                    break;
                }
                c = self.skip(c, hi);
            }
            if let Some((name, next)) = self.name(p, c) {
                if matches!(self.text(next, c), "" | "=" | "{") {
                    let last = self.last(p, c);
                    self.push(name, SymbolKind::Constant, "enum_value", p, last);
                }
            }
            p = if self.text(c, hi) == "," {
                c + 1
            } else {
                c.max(p + 1)
            };
        }
    }

    /// Whether the token at `c` is an operator, symbol or word.
    fn operator(&self, c: usize) -> bool {
        let t = self.toks[c];
        t.class == TokenClass::Operator
            || matches!(
                t.text.as_str(),
                "and" | "or" | "xor" | "not" | "shl" | "shr" | "div" | "mod"
            )
    }

    /// The routines a concept requires, on lines of its body `[lo, hi)`.
    fn concept(&mut self, lo: usize, hi: usize) {
        let mut j = self.line_from(lo);
        while self.line_pos(j) < hi {
            let Line { pos, end, .. } = self.lines[j];
            let routine = ROUTINES.contains(&self.text(pos, hi));
            j = if routine && self.routine(pos, self.line_pos(end).min(hi), true) {
                end
            } else {
                j + 1
            };
        }
    }

    /// Keeps the owner hints that name a type of the file, and those of
    /// methods, whose type may be declared next to it.
    fn finish(self) -> Vec<SymbolDecl> {
        let types: HashSet<String> = self
            .out
            .iter()
            .filter(|s| s.kind == SymbolKind::Type)
            .map(|s| s.name.clone())
            .collect();
        let mut out = self.out;
        for s in &mut out {
            let method = s.kind == SymbolKind::Method;
            s.owner = s.owner.take().filter(|o| method || types.contains(o));
        }
        out
    }
}

#[cfg(test)]
mod tests;
