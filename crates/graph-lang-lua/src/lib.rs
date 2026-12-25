//! Lua extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer (default dialect, `//` and `/*`
//! not comments), except strings, long brackets and comments, which [`lex`]
//! finds first. Blocks are matched with `graph_core::scan::keyword_close_table`
//! over `function`/`if`/`do` ... `end` and `repeat` ... `until` (`while` and
//! `for` open their block with `do`).
//!
//! | Lua | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `function f()`, `f = function()` | Function | `function` |
//! | `function M.f()`, `M.f = function()` (`M` a table of the file) | Method | `function` |
//! | `function M:f()` | Method | `function` |
//! | a function field in a table constructor, `{ f = function() end }`, also of a module returned as `return { ... }` | Method | `function` |
//! | `local function f()`, `local f = function()` | Function | `local function` |
//! | `M = {...}`, `local M = {...}`, `M.sub = {...}` outside functions | Type when it holds functions (fields or `function M.f`), else Variable | `table` |
//!
//! A function is named by its last name segment (`f` for `function a.b.f`)
//! and carries the segment before it (`b`) as its owner hint when that is a
//! table declared in the file, so `--grain class` rolls it up under the
//! table. A colon function always is a Method; its owner hint is kept under
//! the same rule.
//!
//! A function spans from `function` (or `local`, or the first name of an
//! assignment) through its `end`; a table from the first name through its
//! `}`. Function bodies are scanned for nested function declarations (not
//! for tables); anonymous function bodies too. Bodies nested more than
//! [`MAX_DEPTH`] deep are not scanned. A function whose `end` is missing
//! (unbalanced blocks) spans its header only. An unterminated string, long
//! string or long comment sets `has_errors` and the file gets tokens only.
//!
//! Known limits: a table returned as `return { ... }` is not itself a
//! symbol (its fields are); fields of a table passed as an argument
//! (`setmetatable(t, { __index = function ... })`) and functions stored with
//! a computed key (`M["f"] = function`, `{ ["/x"] = ... }`) are not symbols;
//! multiple assignment (`a, b = function() end, 1`) is skipped.
use graph_core::scan::{close_table, code_index, keyword_close_table, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use std::collections::HashSet;

pub mod lex;

pub struct LuaExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` (floor division) and `/*` not comments.
pub const LUA_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &["function", "local function", "table"];

/// Lua's reserved words (`goto` from 5.2).
const KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "goto", "if", "in",
    "local", "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

/// Block openers and their closers.
const PAIRS: &[(&str, &str)] = &[
    ("function", "end"),
    ("if", "end"),
    ("do", "end"),
    ("repeat", "until"),
];

/// Nesting depth past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

impl Extractor for LuaExtractor {
    fn language(&self) -> &str {
        "lua"
    }

    fn extensions(&self) -> &[&str] {
        &["lua"]
    }

    fn version(&self) -> String {
        format!("lua-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens)
        };
        // A reserved word right after `.` or `:` is a field name (invalid
        // Lua, but tokens stay what they are). `goto` is a name in Lua 5.1
        // and LuaJIT: a keyword only in `goto label` (a name follows on its
        // line, then not `=`, `(`, `.`, `:`, `[`, `,`, `{` or a string on
        // that line).
        mark_keywords(&mut tokens, KEYWORDS, |t, i| {
            let field = i > 0
                && matches!(t[i - 1].text.as_str(), "." | ":")
                && t[i - 1].span.end == t[i].span.start;
            let goto_name = t[i].text == "goto"
                && !(t.get(i + 1).is_some_and(|n| {
                    n.class == TokenClass::Identifier && n.span.start_line == t[i].span.end_line
                }) && t.get(i + 2).is_none_or(|a| {
                    a.span.start_line != t[i + 1].span.end_line
                        || (a.class != TokenClass::Literal
                            && !matches!(a.text.as_str(), "=" | "(" | "." | ":" | "[" | "," | "{"))
                }));
            field || goto_name
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// Symbols in Lua tokens (as produced by [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let toks: Vec<TokenDecl> = code.iter().map(|&i| tokens[i].clone()).collect();
    let mut s = Scanner {
        blocks: keyword_close_table(&toks, PAIRS, false),
        closes: close_table(&toks),
        toks: &toks,
        out: Vec::new(),
        depth: 0,
    };
    s.body(0, toks.len(), true);
    s.finish()
}

/// A symbol before owners and table kinds are settled.
struct Pending {
    name: String,
    lang: &'static str,
    first: usize,
    last: usize,
    form: Form,
    /// The name segment before the last one (`M` in `M.f`), if any.
    owner: Option<String>,
}

enum Form {
    /// `function f`, `local function f`, `f = function`.
    Plain,
    /// `function M.f` / `M.f = function`: a Method when `M` is a table.
    Dotted,
    /// `function M:f` or a function field of a table: always a Method.
    Method,
    /// A table; `true` when a function field was found in it.
    Table(bool),
}

struct Scanner<'a> {
    /// Code tokens (comments dropped).
    toks: &'a [TokenDecl],
    /// [`keyword_close_table`] of `toks` over [`PAIRS`].
    blocks: Vec<Option<usize>>,
    /// [`close_table`] of `toks`.
    closes: Vec<Option<usize>>,
    out: Vec<Pending>,
    depth: usize,
}

impl Scanner<'_> {
    fn text(&self, c: usize) -> &str {
        &self.toks[c].text
    }

    fn is_ident(&self, c: usize) -> bool {
        self.toks[c].class == TokenClass::Identifier && !KEYWORDS.contains(&self.text(c))
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        self.toks[a].span.end == self.toks[b].span.start
    }

    /// Whether the `=` at `c` is an assignment (not part of `==`, `~=`,
    /// `<=` or `>=`).
    fn assign_at(&self, c: usize, hi: usize) -> bool {
        self.text(c) == "="
            && !(c > 0
                && self.adjacent(c - 1, c)
                && matches!(self.text(c - 1), "=" | "~" | "<" | ">"))
            && !(c + 1 < hi && self.adjacent(c, c + 1) && self.text(c + 1) == "=")
    }

    /// Whether a statement can start at `c`: the previous token ends one
    /// (a name, literal, closer or block word) rather than leaving an
    /// expression open.
    fn stmt_start(&self, c: usize, lo: usize) -> bool {
        if c == lo {
            return true;
        }
        let p = &self.toks[c - 1];
        match p.text.as_str() {
            ";" | ")" | "]" | "}" | "end" | "do" | "then" | "else" | "repeat" | "break" => true,
            "and" | "or" | "not" | "local" | "return" | "in" | "function" | "goto" | "until"
            | "if" | "elseif" | "while" | "for" => false,
            _ => matches!(p.class, TokenClass::Identifier | TokenClass::Literal),
        }
    }

    fn body(&mut self, lo: usize, hi: usize, top: bool) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, top);
        self.depth -= 1;
    }

    /// Declarations in code positions `[lo, hi)`; `top` is false inside a
    /// function body (no tables there).
    fn body_inner(&mut self, lo: usize, hi: usize, top: bool) {
        let mut c = lo;
        while c < hi {
            let t = self.text(c);
            if t == "local" && c + 1 < hi && self.text(c + 1) == "function" {
                c = self.function_stmt(c, c + 1, hi);
                continue;
            }
            if t == "function" {
                c = self.function_stmt(c, c, hi);
                continue;
            }
            if top && t == "return" && c + 1 < hi && self.text(c + 1) == "{" {
                // A module returned as a table constructor: its fields.
                if let Some(close) = self.closes[c + 1].filter(|&x| x < hi) {
                    if self.depth < MAX_DEPTH {
                        self.depth += 1;
                        self.fields(c + 2, close);
                        self.depth -= 1;
                    }
                    c = close + 1;
                    continue;
                }
            }
            if (t == "local" || self.is_ident(c)) && self.stmt_start(c, lo) {
                if let Some(next) = self.assignment(c, hi, top) {
                    c = next;
                    continue;
                }
            }
            c += 1;
        }
    }

    /// `[local] function name...(...) ... end` from `start` (keyword at
    /// `kw`): records it and scans its body; returns where to go on.
    fn function_stmt(&mut self, start: usize, kw: usize, hi: usize) -> usize {
        let local = kw != start;
        // The name chain: `a.b.c` and an optional `:m`.
        let mut segs = Vec::new();
        let mut k = kw + 1;
        let mut colon = false;
        while k < hi && self.is_ident(k) {
            segs.push(k);
            k += 1;
            if k + 1 < hi
                && !colon
                && !local
                && matches!(self.text(k), "." | ":")
                && self.is_ident(k + 1)
            {
                colon = self.text(k) == ":";
                k += 1;
                continue;
            }
            break;
        }
        let end = self.blocks[kw].filter(|&e| e < hi);
        if segs.is_empty() {
            // An anonymous function: its body may hold local functions.
            return match end {
                Some(e) => {
                    self.body(kw + 1, e, false);
                    e + 1
                }
                None => kw + 1,
            };
        }
        if k >= hi || self.text(k) != "(" {
            return kw + 1;
        }
        let name = self.text(*segs.last().unwrap_or(&k)).to_string();
        let owner = (segs.len() > 1).then(|| self.text(segs[segs.len() - 2]).to_string());
        let (form, lang) = match () {
            _ if local => (Form::Plain, "local function"),
            _ if colon => (Form::Method, "function"),
            _ if segs.len() > 1 => (Form::Dotted, "function"),
            _ => (Form::Plain, "function"),
        };
        let header_end = self.closes[k].filter(|&x| x < hi).unwrap_or(k);
        let last = end.unwrap_or(header_end);
        self.out.push(Pending {
            name,
            lang,
            first: start,
            last,
            form,
            owner,
        });
        match end {
            Some(e) => {
                self.body(header_end + 1, e, false);
                e + 1
            }
            None => header_end + 1,
        }
    }

    /// `[local] name[.name]* [<attrib>] = function ... end` or `= { ... }`
    /// from `c`; returns where to go on, or `None` if it is not one.
    fn assignment(&mut self, c: usize, hi: usize, top: bool) -> Option<usize> {
        let local = self.text(c) == "local";
        let mut k = if local { c + 1 } else { c };
        let mut segs = Vec::new();
        while k < hi && self.is_ident(k) {
            segs.push(k);
            k += 1;
            if !local && k + 1 < hi && self.text(k) == "." && self.is_ident(k + 1) {
                k += 1;
                continue;
            }
            break;
        }
        if segs.is_empty() {
            return None;
        }
        // Lua 5.4 attributes: `local x <const> = ...`.
        if local
            && k + 2 < hi
            && self.text(k) == "<"
            && self.is_ident(k + 1)
            && self.text(k + 2) == ">"
        {
            k += 3;
        }
        if k + 1 >= hi || !self.assign_at(k, hi) {
            return None;
        }
        let v = k + 1;
        let name = self.text(*segs.last()?).to_string();
        let owner = (segs.len() > 1).then(|| self.text(segs[segs.len() - 2]).to_string());
        match self.text(v) {
            "function" if v + 1 < hi && self.text(v + 1) == "(" => {
                let end = self.blocks[v].filter(|&e| e < hi)?;
                let (form, lang) = match () {
                    _ if local => (Form::Plain, "local function"),
                    _ if segs.len() > 1 => (Form::Dotted, "function"),
                    _ => (Form::Plain, "function"),
                };
                self.out.push(Pending {
                    name,
                    lang,
                    first: c,
                    last: end,
                    form,
                    owner,
                });
                let header_end = self.closes[v + 1].filter(|&x| x < end).unwrap_or(v + 1);
                self.body(header_end + 1, end, false);
                Some(end + 1)
            }
            "{" if top => {
                let close = self.closes[v].filter(|&x| x < hi)?;
                self.table(name, owner, c, v, close);
                Some(close + 1)
            }
            _ => None,
        }
    }

    /// A table symbol from `first` whose constructor is `{` at `open` to
    /// `close`; its fields are scanned for functions and tables.
    fn table(
        &mut self,
        name: String,
        owner: Option<String>,
        first: usize,
        open: usize,
        close: usize,
    ) {
        let at = self.out.len();
        self.out.push(Pending {
            name,
            lang: "table",
            first,
            last: close,
            form: Form::Table(false),
            owner,
        });
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        let has_fn = self.fields(open + 1, close);
        self.depth -= 1;
        self.out[at].form = Form::Table(has_fn);
    }

    /// Fields of a table constructor in `[lo, hi)`: `name = function` and
    /// `name = {`. Returns whether a function field was found.
    fn fields(&mut self, lo: usize, hi: usize) -> bool {
        let mut has_fn = false;
        let mut c = lo;
        while c < hi {
            let field_start = c == lo || matches!(self.text(c - 1), "," | ";");
            if field_start && self.is_ident(c) && c + 2 < hi && self.assign_at(c + 1, hi) {
                let v = c + 2;
                let name = self.text(c).to_string();
                match self.text(v) {
                    "function" if v + 1 < hi && self.text(v + 1) == "(" => {
                        if let Some(end) = self.blocks[v].filter(|&e| e < hi) {
                            has_fn = true;
                            self.out.push(Pending {
                                name,
                                lang: "function",
                                first: c,
                                last: end,
                                form: Form::Method,
                                owner: None,
                            });
                            let header_end =
                                self.closes[v + 1].filter(|&x| x < end).unwrap_or(v + 1);
                            self.body(header_end + 1, end, false);
                            c = end + 1;
                            continue;
                        }
                    }
                    "{" => {
                        if let Some(close) = self.closes[v].filter(|&x| x < hi) {
                            self.table(name, None, c, v, close);
                            c = close + 1;
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            match self.text(c) {
                "function" => {
                    // An anonymous function value.
                    match self.blocks[c].filter(|&e| e < hi) {
                        Some(e) => {
                            self.body(c + 1, e, false);
                            c = e + 1;
                        }
                        None => c += 1,
                    }
                }
                "(" | "[" | "{" => match self.closes[c].filter(|&x| x < hi) {
                    Some(x) => c = x + 1,
                    None => c += 1,
                },
                _ => c += 1,
            }
        }
        has_fn
    }

    /// Settles owner hints (kept when they name a table of the file) and
    /// table kinds (Type when holding functions).
    fn finish(self) -> Vec<SymbolDecl> {
        let tables: HashSet<&str> = self
            .out
            .iter()
            .filter(|p| matches!(p.form, Form::Table(_)))
            .map(|p| p.name.as_str())
            .collect();
        let owned: HashSet<&str> = self
            .out
            .iter()
            .filter(|p| matches!(p.form, Form::Dotted | Form::Method))
            .filter_map(|p| p.owner.as_deref())
            .filter(|o| tables.contains(o))
            .collect();
        self.out
            .iter()
            .map(|p| {
                let owner = p
                    .owner
                    .clone()
                    .filter(|o| tables.contains(o.as_str()) && !matches!(p.form, Form::Table(_)));
                let kind = match p.form {
                    Form::Plain => SymbolKind::Function,
                    Form::Dotted if owner.is_some() => SymbolKind::Method,
                    Form::Dotted => SymbolKind::Function,
                    Form::Method => SymbolKind::Method,
                    Form::Table(has_fn) if has_fn || owned.contains(p.name.as_str()) => {
                        SymbolKind::Type
                    }
                    Form::Table(_) => SymbolKind::Variable,
                };
                SymbolDecl {
                    name: p.name.clone(),
                    kind,
                    lang_kind: Some(p.lang.to_string()),
                    span: span_between(&self.toks[p.first].span, &self.toks[p.last].span),
                    owner,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
