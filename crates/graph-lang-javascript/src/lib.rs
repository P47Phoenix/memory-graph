//! JavaScript extractor: a token-stream scanner, not a parser.
//!
//! | JavaScript | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `function name(...) {...}` (any depth, incl. `async`, generators) | Function | `function` |
//! | `class Name {...}` | Type | `class` |
//! | methods, getters, setters, constructors in a class body | Method | `method` `get` `set` `constructor` |
//! | `const/let/var name = function ...` | Function | `fn_expr` |
//! | `const/let/var name = (...) => ...` / `x => ...` | Function | `arrow_fn` |
//!
//! Each declarator counts (`var a, b = function () {}`); the span of one after
//! the first starts at its name. A name is taken whole, also where the
//! tokenizer splits it at a `$` (`$a`, `a$1`). A class without a name
//! (`class {}`, `class extends A {}`) is no symbol, like a function without
//! one; its methods are.
//!
//! Flow syntax is read too, in files that show they use it (#470): with an
//! `@flow` or `@noflow` comment before the code, or with an `import type`,
//! `export type` or `declare ...` statement at the top level. Any other file
//! is scanned as plain JavaScript. In Flow files type annotations, type
//! parameters, `%checks` and heritage type arguments are skipped, and these
//! declarations are symbols (see `flow.rs`):
//!
//! | Flow | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `type Name<T> = ...;` | Type | `type` |
//! | `opaque type Name: Super = ...;` | Type | `opaque_type` |
//! | `interface Name {...}` | Type | `interface` |
//! | `component Name(...) renders T {...}` | Function | `component` |
//! | `hook useName(...): T {...}` | Function | `hook` |
//! | `declare function` / `component` / `hook` without a body | Function | as above |
//! | `declare class Name {...}` and its method signatures | Type, Method | `class`, `method` ... |
//! | `declare module "m" {...}` | Module | `module` |
//!
//! Spans run from the first keyword (`export`, `async`, `const`, `declare`,
//! ...) through the closing `}` (or, for an arrow with an expression body or
//! a declaration without a body, its `;`).
//! Private members keep their `#` (`#p`). Declarations found inside an arrow
//! body always lie within the arrow's span.
//!
//! A declaration nested in [`MAX_SYMBOL_DEPTH`] (64) or more others is not a
//! symbol; what follows the nest is found as usual.
//!
//! Regex literals are lexed by the tokenizer's `regex_literals` heuristic (a
//! `/` where an operand is expected); a regex it misjudges can still cut a scan
//! short: the extractor then returns fewer symbols, never invalid spans or
//! `has_errors`. A template literal is one token with all its `${...}` hold,
//! so declarations in there are not symbols. Not symbols either: computed
//! members (`[Symbol.iterator]() {}`), class-field arrows
//! (`x = () => {}`), class fields (typed or not), object-literal methods,
//! anonymous `module.exports = function () {}`, `declare var`, Flow enums.
use graph_core::scan::{
    close_table, code_close_table, mark_keywords, matching_close, NestedEnds, Step,
};
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

mod flow;

pub struct JavaScriptExtractor;

/// JavaScript's reserved words (ECMAScript, always reserved). Words that are
/// valid identifiers in some code (`let`, `static`, `yield`, `await`,
/// `async`, `of`, `get`, `set`, and the strict-mode-only `implements`,
/// `package`, ...) stay identifiers.
pub const KEYWORDS: &[&str] = &[
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "new",
    "null",
    "return",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
];

/// What a `{` opens, as far as keyword classing needs to know.
#[derive(Clone, Copy, PartialEq)]
enum Brace {
    /// `switch (...) {`: `default:` there is the keyword.
    Switch,
    /// A class/interface body or an object/type literal: members live here.
    Members,
    /// Anything else (a block).
    Block,
}

/// Classes [`KEYWORDS`] as `keyword` in JavaScript/TypeScript tokens, except
/// where a reserved word is a name:
/// - a property: after `.` / `?.` or a private `#`;
/// - a key or member (`{ default: 1 }`, `{ a; new?: T }`): after `{`, `,`
///   or `;` and before `:` or `?:`, unless the `{` is a switch body;
/// - a method (`delete() {}`, `static get default() {}`, TS
///   `new(): T {}`): in a class body or object literal, after `{ ; } ,`,
///   `static`, `get`, `set`, `async` or `*`, and before `(...)` then `{`
///   (or `:` and a return type, then `{`);
/// - a JSX attribute (`<label for="x" class={c}>`): after an identifier,
///   keyword or string and before a lone `=`.
///
/// Known limits: a brace's kind is guessed from the tokens just before it,
/// so unusual layouts can misclass a member name either way.
pub fn mark_js_keywords(tokens: &mut [TokenDecl]) {
    let closes = close_table(tokens);
    let code: Vec<usize> = (0..tokens.len())
        .filter(|&i| tokens[i].class != TokenClass::Comment)
        .collect();
    let mut pos = vec![usize::MAX; tokens.len()];
    for (k, &i) in code.iter().enumerate() {
        pos[i] = k;
    }
    let mut opens = vec![None; tokens.len()];
    for (o, c) in closes.iter().enumerate() {
        if let Some(c) = *c {
            opens[c] = Some(o);
        }
    }
    fn text<'a>(t: &'a [TokenDecl], code: &[usize], k: usize) -> &'a str {
        code.get(k).map_or("", |&i| t[i].text.as_str())
    }
    // `encl[k]`: kind of the innermost `{` enclosing code token `k`.
    let mut encl = vec![Brace::Block; code.len()];
    let mut stack: Vec<Brace> = Vec::new();
    for (k, e) in encl.iter_mut().enumerate() {
        *e = stack.last().copied().unwrap_or(Brace::Block);
        match text(tokens, &code, k) {
            "{" => {
                let kind = brace_kind(tokens, &code, &pos, &opens, k, *e);
                stack.push(kind);
            }
            "}" => {
                stack.pop();
            }
            _ => {}
        }
    }
    mark_keywords(tokens, KEYWORDS, |t, i| {
        if in_longer_name(i, t.len(), |i| &t[i]) {
            return true;
        }
        let k = pos[i];
        let prev = if k == 0 { "" } else { text(t, &code, k - 1) };
        let (next, next2) = (text(t, &code, k + 1), text(t, &code, k + 2));
        match prev {
            "." | "?." => return true,
            "#" if t[i - 1].span.end == t[i].span.start => return true,
            _ => {}
        }
        if matches!(prev, "{" | "," | ";")
            && (next == ":" || next == "?" && next2 == ":")
            && encl[k] != Brace::Switch
        {
            return true;
        }
        if encl[k] == Brace::Members
            && matches!(
                prev,
                "{" | ";" | "}" | "," | "static" | "get" | "set" | "async" | "*"
            )
            && next == "("
            && method_body_follows(t, &code, &pos, &closes, k + 1)
        {
            return true;
        }
        let attr_prev = k > 0 && {
            let p = &t[code[k - 1]];
            matches!(p.class, TokenClass::Identifier | TokenClass::Keyword)
                || p.class == TokenClass::Literal && p.text.starts_with(['"', '\''])
        };
        attr_prev && next == "=" && next2 != "=" && next2 != ">"
    });
}

/// Kind of the `{` at code position `k`, whose own enclosing brace is `outer`.
fn brace_kind(
    t: &[TokenDecl],
    code: &[usize],
    pos: &[usize],
    opens: &[Option<usize>],
    k: usize,
    outer: Brace,
) -> Brace {
    let Some(p) = k.checked_sub(1) else {
        return Brace::Block;
    };
    let prev = t[code[p]].text.as_str();
    if prev == ")" {
        // `switch (...) {`: find the `(` matching this `)`.
        if let Some(o) = opens[code[p]] {
            let before = pos[o].checked_sub(1).map(|b| t[code[b]].text.as_str());
            if before == Some("switch") {
                return Brace::Switch;
            }
        }
        return Brace::Block;
    }
    if matches!(
        prev,
        "=" | "(" | "," | "[" | "?" | "return" | "||" | "&&" | "??"
    ) || prev == ":" && outer != Brace::Switch
    {
        return Brace::Members;
    }
    // `class A extends B<C> implements D {`, `interface I<T> {`: a short
    // walk back to the declaring word.
    for b in (p.saturating_sub(32)..=p).rev() {
        match t[code[b]].text.as_str() {
            "class" | "interface" => return Brace::Members,
            ";" | "{" | "}" | "(" | ")" | "=" | "=>" => break,
            _ => {}
        }
    }
    Brace::Block
}

/// Whether the `(` at code position `k` closes and is followed by a method
/// body `{`, directly or after a `:` return type.
fn method_body_follows(
    t: &[TokenDecl],
    code: &[usize],
    pos: &[usize],
    closes: &[Option<usize>],
    k: usize,
) -> bool {
    let Some(close) = code.get(k).and_then(|&i| closes[i]) else {
        return false;
    };
    let after = pos[close] + 1;
    match code.get(after).map(|&i| t[i].text.as_str()) {
        Some("{") => true,
        Some(":") => {
            code[after + 1..]
                .iter()
                .take(64)
                .map(|&i| t[i].text.as_str())
                .find(|s| matches!(*s, "{" | ";" | "}" | "=>"))
                == Some("{")
        }
        _ => false,
    }
}

/// Tokenizer dialect used for JavaScript.
pub const JS_TOKENIZER: TokenizerOptions = TokenizerOptions::JAVASCRIPT;

impl Extractor for JavaScriptExtractor {
    fn language(&self) -> &str {
        "javascript"
    }

    fn extensions(&self) -> &[&str] {
        &["js", "mjs", "cjs", "jsx"]
    }

    fn version(&self) -> String {
        // `kw1`: reserved words are classed `keyword` (#143).
        // `deep1`: symbols nest to `MAX_SYMBOL_DEPTH` at most (#463).
        // `scan-2`: Flow annotations and declarations (#470).
        // `scan-3`: template literals nest (#472), and a word of the
        // declaration before is no modifier of the next (#476).
        // `scan-4`: methods named `get`, declarators after the first, classes
        // without a name, names with a `$`, regexes after `if (...)` (#473).
        // `scan-5`: a class without a name after `...` and after a
        // decorator with a `$` in its name (#481).
        format!("javascript-scan-5+kw1+deep1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let mut tokens = tokenize_with(source, JS_TOKENIZER);
        let symbols = symbols(&tokens);
        // After the symbol scan, which reads identifiers as it always has.
        mark_js_keywords(&mut tokens);
        Extraction {
            symbols,
            tokens,
            has_errors: false,
        }
    }
}

/// Symbols nested in this many others or more are not reported (#463): the
/// store's work for a symbol grows with its depth. What follows the nest is.
/// (Unlike [`MAX_DEPTH`], this counts functions in functions, which the scan
/// finds without recursing.)
pub const MAX_SYMBOL_DEPTH: usize = 64;

/// Symbols in JavaScript tokens (as produced with [`JS_TOKENIZER`]); reusable
/// for script embedded in other files.
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    symbols_and_drops(tokens).0
}

/// [`symbols`], plus how many [`keep_nested`] dropped as overlaps, so that
/// tests can see a silent drop.
fn symbols_and_drops(tokens: &[TokenDecl]) -> (Vec<SymbolDecl>, usize) {
    let mut out = scan_tokens(tokens, false).0;
    let dropped = keep_nested(&mut out);
    (out, dropped)
}

/// Sorts `syms` by start (an enclosing symbol before what it contains) and
/// drops every one that partially overlaps a symbol kept before it: the store
/// would reject all symbols of a file for one such pair. Returns how many it
/// dropped. Symbols nested in [`MAX_SYMBOL_DEPTH`] others go too, uncounted.
///
/// A safety net: the scans are written so that nothing overlaps.
pub fn keep_nested(syms: &mut Vec<SymbolDecl>) -> usize {
    syms.sort_by_key(|s| (s.span.start, std::cmp::Reverse(s.span.end)));
    let mut dropped = 0;
    // Ends of the symbols around the current one.
    let mut open: Vec<u32> = Vec::new();
    syms.retain(|s| {
        while open.last().is_some_and(|&end| end <= s.span.start) {
            open.pop();
        }
        let nests = open.last().is_none_or(|&end| s.span.end <= end);
        dropped += usize::from(!nests);
        let keep = nests && open.len() < MAX_SYMBOL_DEPTH;
        if keep {
            open.push(s.span.end);
        }
        keep
    });
    dropped
}

/// The same scan, tolerant of TypeScript syntax: type annotations, generic
/// parameters and return types are skipped; `abstract`/`declare` prefixes,
/// accessibility and `readonly` modifiers, decorators, bodiless signatures
/// (`abstract m(): void;`, `declare function f(): T;`) and typed class fields
/// are understood. Class fields are Variable (`field`), abstract classes have
/// `lang_kind` `abstract_class`. TypeScript-only declarations (interfaces,
/// type aliases, enums, namespaces) are the TypeScript extractor's job.
///
/// Also returns the ends of all class bodies, those without a name included.
pub fn typescript_symbols(tokens: &[TokenDecl]) -> (Vec<SymbolDecl>, HashSet<u32>) {
    scan_tokens(tokens, true)
}

/// Code position just past a TypeScript type starting at code position `c`
/// (`code` indexes `tokens`, e.g. the non-comment tokens), stopping at `hi`:
/// the first `;`, `,`, `=` (not part of a function type's `=>`), closer, or
/// token that cannot continue the type (a word after a complete type, or a
/// `{` after one). Returns `c` if no type starts there.
pub fn type_end(tokens: &[TokenDecl], code: &[usize], c: usize, hi: usize) -> usize {
    Scanner {
        tokens,
        code,
        ts: true,
        depth: Cell::new(0),
        flow: false,
        closes: None,
        memos: Memos::default(),
        class_ends: RefCell::default(),
    }
    .type_end(c, hi)
}

/// [`type_end`] for many lookups over the same tokens: closers come from a
/// [`code_close_table`] and generic-list ends are remembered between calls,
/// so calling [`TypeEnds::type_end`] once per declaration stays linear on
/// long unbalanced input (a fresh [`type_end`] call scans forward each
/// time: `type a = (` x 40k took over a minute, #142).
pub struct TypeEnds<'a> {
    scanner: Scanner<'a>,
}

impl<'a> TypeEnds<'a> {
    /// `closes` must be [`code_close_table`]`(tokens, code)`.
    pub fn new(tokens: &'a [TokenDecl], code: &'a [usize], closes: &'a [Option<usize>]) -> Self {
        debug_assert_eq!(closes.len(), code.len());
        Self {
            scanner: Scanner {
                tokens,
                code,
                ts: true,
                depth: Cell::new(0),
                flow: false,
                closes: Some(closes),
                memos: Memos::default(),
                class_ends: RefCell::default(),
            },
        }
    }

    /// See [`type_end`].
    pub fn type_end(&self, c: usize, hi: usize) -> usize {
        self.scanner.type_end(c, hi)
    }
}

fn scan_tokens(tokens: &[TokenDecl], ts: bool) -> (Vec<SymbolDecl>, HashSet<u32>) {
    let code: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| t.class != TokenClass::Comment)
        .map(|(i, _)| i)
        .collect();
    let closes = code_close_table(tokens, &code);
    let mut s = Scanner {
        tokens,
        code: &code,
        ts,
        flow: false,
        depth: Cell::new(0),
        closes: Some(&closes),
        memos: Memos::default(),
        class_ends: RefCell::default(),
    };
    s.flow = !ts && s.shows_flow();
    let mut out = Vec::new();
    s.scan(0, code.len(), &mut out);
    (out, s.class_ends.into_inner())
}

/// Class member modifiers in TypeScript mode (JavaScript's plus TypeScript's).
const TS_MODIFIERS: &[&str] = &[
    "static",
    "async",
    "get",
    "set",
    "public",
    "private",
    "protected",
    "readonly",
    "abstract",
    "override",
    "declare",
    "accessor",
];

/// Words that an operand follows: an expression does not end at one, and can
/// start after it.
const OPERAND_WORDS: &[&str] = &[
    "as",
    "await",
    "case",
    "default",
    "delete",
    "do",
    "else",
    "extends",
    "in",
    "instanceof",
    "new",
    "of",
    "return",
    "satisfies",
    "throw",
    "typeof",
    "void",
    "yield",
];

/// Words that continue a type after a complete operand (`A extends B`).
const TYPE_WORDS: &[&str] = &[
    "keyof", "typeof", "infer", "is", "extends", "readonly", "unique", "asserts", "new", "in", "as",
];

/// Reserved words that start a statement and are never part of a type.
const STATEMENT_WORDS: &[&str] = &["export", "import", "default", "const", "let", "var"];

/// TypeScript's contextual words that start a declaration when a name (or a
/// module string) follows them: `declare module "m"`, `namespace N`.
const DECLARATION_WORDS: &[&str] = &[
    "declare",
    "abstract",
    "namespace",
    "module",
    "type",
    "async",
];

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    /// TypeScript mode.
    ts: bool,
    /// JavaScript mode, in a file that shows it uses Flow.
    flow: bool,
    /// Nesting of `scan` calls, capped at [`MAX_DEPTH`].
    depth: Cell<usize>,
    /// [`code_close_table`], when built (else each lookup scans forward).
    closes: Option<&'a [Option<usize>]>,
    memos: Memos,
    /// Source ends of the class bodies found.
    class_ends: RefCell<HashSet<u32>>,
}

/// What earlier forward scans found, per position and range end `hi`. A scan
/// can fail, or find an end its caller has no use for, and the next one may
/// start a line further on: each stops where an earlier one has passed.
#[derive(Default)]
struct Memos {
    /// `(open, hi)` -> [`Scanner::angle_close`], filled as scans go.
    angles: NestedEnds,
    /// `(c, hi)` -> [`Scanner::body_brace`] from `c`.
    body_braces: RefCell<HashMap<(usize, usize), Option<usize>>>,
    /// `(c, hi)` from which [`Scanner::expression_end`] finds no end.
    endless: RefCell<HashSet<(usize, usize)>>,
    /// `(c, hi, operand expected, arrow)` -> `Scanner::flow_type_end`.
    flow_types: RefCell<HashMap<(usize, usize, bool, bool), usize>>,
}

/// Deepest nesting of declarations scanned (classes in functions in
/// classes ...). Deeper declarations are not reported, their enclosing ones
/// are: this bounds the recursion so adversarial input cannot overflow the
/// indexer thread's stack.
pub const MAX_DEPTH: usize = 256;

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    /// Whether type annotations are read, TypeScript's or Flow's.
    fn typed(&self) -> bool {
        self.ts || self.flow
    }

    fn is_ident(&self, c: usize) -> bool {
        self.tok(c).class == TokenClass::Identifier
    }

    fn close_of(&self, c: usize) -> Option<usize> {
        if let Some(closes) = self.closes {
            return closes[c];
        }
        let close = matching_close(self.tokens, self.code[c])?;
        self.code.binary_search(&close).ok()
    }

    /// `=` directly followed by `>`.
    fn is_arrow(&self, c: usize, hi: usize) -> bool {
        c + 1 < hi
            && self.text(c) == "="
            && self.text(c + 1) == ">"
            && self.tok(c).span.end == self.tok(c + 1).span.start
    }

    /// See [`is_member_name`].
    fn after_dot(&self, c: usize) -> bool {
        is_member_name(c, |k| self.tok(k))
    }

    /// Whether a name can start at `c`: a word, or the `$` of `$a`.
    fn is_name(&self, c: usize) -> bool {
        self.is_ident(c) || self.text(c) == "$"
    }

    /// See [`name_end`].
    fn name_end(&self, c: usize, hi: usize) -> usize {
        name_end(c, hi, |k| self.tok(k))
    }

    /// The text at `c`, but `$` for a part of a name with one, which is no
    /// keyword whatever it says.
    fn word(&self, c: usize) -> &str {
        if self.in_longer_name(c) {
            "$"
        } else {
            self.text(c)
        }
    }

    /// See [`in_longer_name`].
    fn in_longer_name(&self, c: usize) -> bool {
        in_longer_name(c, self.code.len(), |k| self.tok(k))
    }

    /// Start of the declaration whose keyword is at `c`: back over its
    /// modifiers, not past `lo`.
    fn start_of(&self, mut c: usize, lo: usize) -> usize {
        while c > lo && self.is_modifier(c - 1) {
            c -= 1;
        }
        c
    }

    /// Whether the word at `c` is a modifier of the declaration that goes on
    /// after it.
    fn is_modifier(&self, c: usize) -> bool {
        (match self.text(c) {
            "export" | "default" => true,
            // Names, unless the declaration follows on their line.
            "async" => self.same_line(c + 1),
            "abstract" => self.ts && self.same_line(c + 1),
            "declare" => self.typed() && self.same_line(c + 1),
            _ => false,
        }) && !self.in_longer_name(c)
            && !if self.ts {
                is_operand_word(c, |k| self.tok(k))
            } else {
                self.after_dot(c)
            }
    }

    /// Pushes a symbol whose name starts at `name`.
    fn push(
        &self,
        out: &mut Vec<SymbolDecl>,
        name: usize,
        kind: SymbolKind,
        lang: &str,
        span: (usize, usize),
    ) {
        // Private members keep their `#`: `#p` and `p` are different names.
        // So does Flow's `@@iterator`.
        let first = match self.glued(name) {
            true if self.text(name - 1) == "#" => name - 1,
            true if self.symbol_name(name.saturating_sub(2), name) => name - 2,
            _ => name,
        };
        let name = (first, self.name_end(name, self.code.len()));
        self.push_named(out, name, kind, lang, span);
    }

    /// Scan code positions `[lo, hi)` for declarations, at any depth. None
    /// overlaps another: each lies within one it is found in, and starts after
    /// the end of the one before it.
    fn scan(&self, lo: usize, hi: usize, out: &mut Vec<SymbolDecl>) {
        let depth = self.depth.get();
        if depth >= MAX_DEPTH {
            return;
        }
        self.depth.set(depth + 1);
        self.scan_level(lo, hi, out);
        self.depth.set(depth);
    }

    fn scan_level(&self, lo: usize, hi: usize, out: &mut Vec<SymbolDecl>) {
        // `first`: what lies before it belongs to the last declaration, and is
        // no modifier of the next one.
        let (mut c, mut first) = (lo, lo);
        // Names after the first in the `const`, `let` and `var` seen so far,
        // the next one last: those of a statement within another's value come
        // before the rest of the outer one's.
        let mut declarators = Vec::new();
        while c < hi {
            while declarators.last().is_some_and(|&name| name < c) {
                declarators.pop();
            }
            let next = match self.text(c) {
                _ if declarators.last() == Some(&c) => self.declarator(c, c, hi, out),
                "function" | "class" | "const" | "let" | "var"
                    if self.after_dot(c) || self.in_longer_name(c) =>
                {
                    None
                }
                _ if self.flow && (self.after_dot(c) || self.in_longer_name(c)) => None,
                "function" => self.function(c, first, hi, out),
                "class" => self.class(c, first, hi, out),
                "const" | "let" | "var" => {
                    let known = declarators.len();
                    self.more_declarators(c, hi, &mut declarators);
                    declarators[known..].reverse();
                    self.declarator(c + 1, self.start_of(c, first), hi, out)
                }
                _ if self.flow => self.flow_declaration(c, (lo, first), hi, out),
                _ => None,
            };
            if let Some(next) = next {
                first = next;
            }
            c = next.unwrap_or(c + 1);
        }
    }

    /// `function [*] name (...) {...}`; returns where to continue (inside
    /// the body, so nested functions are found too).
    fn function(
        &self,
        kw: usize,
        lo: usize,
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let mut c = kw + 1;
        if c < hi && self.text(c) == "*" {
            c += 1;
        }
        if c + 1 >= hi || !self.is_name(c) {
            return None;
        }
        let name = c;
        let mut paren = self.name_end(name, hi);
        if self.typed() && self.at(paren, hi, "<") {
            paren = self.angle_close(paren, hi)? + 1;
        }
        if paren >= hi || self.text(paren) != "(" {
            return None;
        }
        let params_close = self.close_of(paren).filter(|&p| p < hi)?;
        let mut open = params_close + 1;
        if self.typed() && self.at(open, hi, ":") {
            open = self.return_type_end(open, hi, false);
        }
        let start = self.start_of(kw, lo);
        if self.declared(start, kw) && !self.at(open, hi, "{") {
            let name = (name, self.name_end(name, hi));
            return self.signature(name, "function", start, open, hi, out);
        }
        if self.ts && self.signature_ends(start, open, hi) {
            // `declare function f(): T;` or an overload signature.
            let name = (name, self.name_end(name, hi));
            return self.signature(name, "function", start, open, hi, out);
        }
        if open >= hi || self.text(open) != "{" {
            return None;
        }
        let close = self.close_of(open).filter(|&p| p < hi)?;
        self.push(out, name, SymbolKind::Function, "function", (start, close));
        Some(open + 1)
    }

    /// Whether a function without a body that starts at `start` ends before
    /// `c`: at a `;`, or where one can be left out (#481), which is before a
    /// `}`, a line break or the end, if the function is a statement.
    fn signature_ends(&self, start: usize, c: usize, hi: usize) -> bool {
        self.at(c, hi, ";")
            || (start == 0
                || !self.same_line(start)
                || matches!(self.text(start - 1), ";" | "{" | "}"))
                && (c >= hi || self.text(c) == "}" || self.text(c) != "{" && !self.same_line(c))
    }

    /// The first `{` at or after `c`, skipping `(`/`[` groups; `None` at
    /// `;`, a closer, an unmatched group, the header of an `enum` or `hi` (and
    /// in TypeScript mode at an interface's header, and at `=`: `class A type
    /// B = {` has the alias's `{`). Every position the walk passes
    /// has the same answer, so they are all remembered: a long run of
    /// `class A ` stays linear instead of one walk to the end per `class`.
    fn body_brace(&self, mut c: usize, hi: usize) -> Option<usize> {
        let mut visited = Vec::new();
        let r = loop {
            if c >= hi {
                break None;
            }
            if let Some(&r) = self
                .memos
                .body_braces
                .borrow()
                .get(&(c, hi))
                .filter(|_| memo_on())
            {
                break r;
            }
            visited.push(c);
            match self.text(c) {
                "{" => break Some(c),
                ";" | "}" | ")" | "]" => break None,
                // Taken for the class's body, an enum's would give both the
                // class's fields and the enum's members (#475).
                "enum" if !self.after_dot(c) && !self.in_longer_name(c) => break None,
                "=" if self.ts && !self.is_arrow(c, hi) => break None,
                "interface"
                    if self.ts
                        && !self.after_dot(c)
                        && !self.in_longer_name(c)
                        && c + 1 < hi
                        && self.is_name(c + 1) =>
                {
                    break None;
                }
                "(" | "[" => match self.close_of(c) {
                    Some(p) => c = p + 1,
                    None => break None,
                },
                // `extends Component<{a: T}> {`.
                "<" if self.typed() => c = self.angle_close(c, hi).unwrap_or(c) + 1,
                _ => c += 1,
            }
        };
        let mut memo = self.memos.body_braces.borrow_mut();
        for v in visited {
            memo.insert((v, hi), r);
        }
        r
    }

    /// `class [Name] [extends X] {...}` and its methods. Without a name it is
    /// no symbol, like a function without one, but its methods are.
    fn class(&self, kw: usize, lo: usize, hi: usize, out: &mut Vec<SymbolDecl>) -> Option<usize> {
        let name = kw + 1;
        if name >= hi {
            return None;
        }
        // (`enum class {` misses a name of its own.) As it is an expression,
        // it is no JSX text such as `the class {name}`.
        let unnamed = !self.in_longer_name(name)
            && match self.text(name) {
                "{" | "extends" => true,
                // `class<T> {}`.
                "<" => self.typed(),
                // A name too, if none follows.
                "implements" => self.typed() && name + 1 < hi && self.is_name(name + 1),
                _ => false,
            };
        if !(unnamed && self.expression_can_start(kw) || !unnamed && self.is_name(name)) {
            return None;
        }
        // The body is the first `{` after the heritage clause, skipping whole
        // groups (`extends mix({ a() {} })`).
        let mut open = if unnamed {
            name
        } else {
            self.name_end(name, hi)
        };
        if self.ts && self.at(open, hi, "<") {
            open = self.angle_close(open, hi)? + 1;
        }
        // Words, as in the JSX text `a world class reader and a <b>{c}</b>`.
        if open < hi
            && self.is_name(open)
            && !matches!(self.text(open), "extends" | "implements" | "mixins")
        {
            return None;
        }
        let open = self.body_brace(open, hi)?;
        let close = self.close_of(open).filter(|&p| p < hi)?;
        let start = self.start_of(kw, lo);
        let lang = if self.ts && (start..kw).any(|c| self.text(c) == "abstract") {
            "abstract_class"
        } else {
            "class"
        };
        let declared = self.declared(start, kw);
        if !unnamed {
            self.push(out, name, SymbolKind::Type, lang, (start, close));
        }
        self.class_ends
            .borrow_mut()
            .insert(self.tok(close).span.end);
        if self.ts {
            self.ts_class_body(open + 1, close, out);
        } else {
            self.class_body(open + 1, close, declared, out);
        }
        Some(close + 1)
    }

    /// Whether an expression can start at the `class` at `kw`, going by what
    /// is before it: no operand, or its decorators.
    fn expression_can_start(&self, kw: usize) -> bool {
        let mut c = kw;
        if self.ts && c > 0 && self.text(c - 1) == "abstract" && !self.after_dot(c - 1) {
            c -= 1;
        }
        if c == 0 {
            return true;
        }
        let prev = c - 1;
        match self.tok(prev).class {
            // (`@a$1` ends in one.)
            TokenClass::Literal => return self.decorates(prev),
            TokenClass::Identifier | TokenClass::Keyword => {}
            // `<T>class {}` is a cast, `<p>class {name}</p>` is not.
            _ => {
                return match self.text(prev) {
                    ";" | "}" | "]" => false,
                    "$" => self.decorates(prev),
                    // The `...` of `f(...class {})`.
                    "." => prev > 1 && self.text(prev - 1) == "." && self.text(prev - 2) == ".",
                    ">" => self.ts || prev > 0 && self.is_arrow(prev - 1, c),
                    _ => true,
                };
            }
        }
        if !self.after_dot(prev) && !self.in_longer_name(prev) {
            return OPERAND_WORDS.contains(&self.text(prev)) || self.decorates(prev);
        }
        self.decorates(prev)
    }

    /// Whether the name that ends at `c` is a decorator's, `@a.b`.
    fn decorates(&self, mut c: usize) -> bool {
        loop {
            // To the start of a name with a `$`.
            while self.glued(c) && self.is_name_part(c - 1) {
                c -= 1;
            }
            if c < 2 || self.text(c - 1) != "." || !self.is_name_part(c - 2) {
                return c > 0 && self.text(c - 1) == "@";
            }
            c -= 2;
        }
    }

    /// Whether the token at `c` can be a part of a name: `a`, `$` and `1` in
    /// `a$1`.
    fn is_name_part(&self, c: usize) -> bool {
        match self.tok(c).class {
            TokenClass::Identifier | TokenClass::Keyword => true,
            TokenClass::Literal => self.text(c).starts_with(|c: char| c.is_ascii_digit()),
            _ => self.text(c) == "$",
        }
    }

    /// `declared`: the body of a Flow `declare class`, whose methods are
    /// signatures.
    fn class_body(&self, lo: usize, hi: usize, declared: bool, out: &mut Vec<SymbolDecl>) {
        let mut c = lo;
        // Just past a decorator of a Flow class.
        let mut decorated = lo;
        while c < hi {
            // `x = a.static` and `x = a.#get`: no member starts at the name.
            if self.after_dot(c) {
                c += 1 + usize::from(self.text(c) == "#");
                continue;
            }
            if self.flow && self.text(c) == "@" && !self.symbol_name(c, hi) {
                c = self.decorator_end(c, hi);
                decorated = c;
                continue;
            }
            if matches!(self.word(c), "function" | "class") && !self.member_start(c, lo, declared) {
                if let Some(end) = self.value_end(c, hi) {
                    // (With its `async`.)
                    let start = c - usize::from(self.text(c - 1) == "async");
                    self.scan(start, end + 1, out);
                    c = end + 1;
                    continue;
                }
            }
            // Member start: modifiers, then a name, then `(`.
            let start = c;
            let mut lang = "method";
            let mut n = c;
            while n < hi {
                if self.symbol_name(n, hi) {
                    n += 2;
                    continue;
                }
                if !matches!(self.text(n), "static" | "async" | "get" | "set" | "*" | "#") {
                    break;
                }
                // `get(a) {}`, `get$a() {}`: the name, or its start.
                if n + 1 < hi && matches!(self.text(n + 1), "(" | "<") || self.in_longer_name(n) {
                    break;
                }
                if matches!(self.text(n), "get" | "set") {
                    lang = if self.text(n) == "get" { "get" } else { "set" };
                }
                n += 1;
            }
            let paren = if n < hi && self.is_name(n) {
                self.name_end(n, hi)
            } else {
                n
            };
            // Whether `word` is the whole name.
            let named = |word: &str| paren == n + 1 && self.text(n) == word;
            // `static (): T` in a `declare class` has no name: a class itself
            // can be called.
            if declared && n == c && named("static") {
                c = paren;
                continue;
            }
            if paren > n && self.at(paren, hi, "(") {
                if let Some(params) = self.close_of(paren).filter(|&p| p + 1 < hi) {
                    if self.text(params + 1) == "{" {
                        if let Some(close) = self.close_of(params + 1).filter(|&p| p < hi) {
                            if named("constructor") {
                                lang = "constructor";
                            }
                            // `x = function () {}` declares no method.
                            if !named("function") || self.member_start(c, lo, declared) {
                                self.push(out, n, SymbolKind::Method, lang, (start, close));
                            }
                            self.scan(params + 2, close, out);
                            c = close + 1;
                            continue;
                        }
                    }
                }
            }
            if self.flow && paren > n && (c == decorated || self.member_start(c, lo, declared)) {
                if let Some(next) = self.flow_method((start, n, paren), lang, hi, declared, out) {
                    c = next;
                    continue;
                }
            }
            if n > c {
                // Nothing starts within a run of modifiers either.
                c = n;
                continue;
            }
            // Skip anything else (fields, stray tokens), whole groups at a time.
            c = match self.text(c) {
                "(" | "[" | "{" => self.group(c, hi, out),
                _ => paren.max(c + 1),
            };
        }
    }

    /// Whether `c` is at the `@@` of a Flow name such as `@@iterator`.
    fn symbol_name(&self, c: usize, hi: usize) -> bool {
        self.flow && self.at(c, hi, "@") && self.at(c + 1, hi, "@") && self.glued(c + 1)
    }

    /// Scans the group at `c` in a class body: a part of a field's value or a
    /// `static {...}`, which hold no members but can hold declarations.
    /// Returns where to go on.
    fn group(&self, c: usize, hi: usize, out: &mut Vec<SymbolDecl>) -> usize {
        let Some(close) = self.close_of(c).filter(|&p| p < hi) else {
            return hi;
        };
        self.scan(c + 1, close, out);
        close + 1
    }

    /// The `}` of the class or function in a field's value whose keyword is
    /// at `kw`.
    fn value_end(&self, kw: usize, hi: usize) -> Option<usize> {
        let mut c = kw + 1;
        if self.text(kw) == "function" {
            // `*`, one name and, in Flow, type parameters.
            c += usize::from(self.at(c, hi, "*"));
            c = self.name_end(c, hi);
            if self.flow && self.at(c, hi, "<") {
                c = self.angle_close(c, hi)? + 1;
            }
            if !self.at(c, hi, "(") {
                return None;
            }
            c = self.close_of(c)? + 1;
            if self.flow && self.at(c, hi, ":") {
                c = self.return_type_end(c, hi, false);
            }
            if !self.at(c, hi, "{") {
                return None;
            }
        }
        let open = self.body_brace(c, hi)?;
        self.close_of(open).filter(|&p| p < hi)
    }

    /// Just past the decorator whose `@` is at `c`, `@a.b(...)`. Its name is
    /// one dotted path, so that the member's name after it (`@dec m() {}`) is
    /// not taken for a part of it (#266).
    fn decorator_end(&self, mut c: usize, hi: usize) -> usize {
        c += 1;
        if c < hi && self.is_ident(c) {
            c += 1;
            while c + 1 < hi && self.text(c) == "." && self.is_ident(c + 1) {
                c += 2;
            }
        }
        if self.at(c, hi, "(") {
            c = self.close_of(c).map_or(hi, |p| p + 1);
        }
        c
    }

    /// Adds to `found` where the names after the first in the `const`, `let`
    /// or `var` at `kw` start, if they can be a function's.
    ///
    /// Reads to the end of the statement, or to the next such word, whose
    /// names are looked for from there: no token is read twice.
    fn more_declarators(&self, kw: usize, hi: usize, found: &mut Vec<usize>) {
        let mut c = kw + 1;
        if c >= hi || !(self.is_name(c) || matches!(self.text(c), "{" | "[")) {
            return;
        }
        let mut last = c;
        while c < hi {
            match self.text(c) {
                ";" | ")" | "]" | "}" => return,
                "const" | "let" | "var" if !self.after_dot(c) && !self.in_longer_name(c) => return,
                "(" | "[" | "{" => {
                    let Some(close) = self.close_of(c).filter(|&p| p < hi) else {
                        return;
                    };
                    last = close;
                    c = close + 1;
                    continue;
                }
                "," => {
                    let end = self.name_end(c + 1, hi);
                    if ["=", ":", "!"].iter().any(|t| self.at(end, hi, t)) {
                        found.push(c + 1);
                    }
                }
                _ if self.ends_expression(c, hi) => return,
                _ if c > last && !self.line_goes_on(last, c) => return,
                _ => {}
            }
            last = c;
            c += 1;
        }
    }

    /// `name = function ... {}` or `name = (...) => ...`, in a `const`, `let`
    /// or `var` statement. Its symbol starts at `start`.
    fn declarator(
        &self,
        name: usize,
        start: usize,
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        if name + 2 >= hi || !self.is_name(name) {
            return None;
        }
        let mut eq = self.name_end(name, hi);
        if self.ts && self.at(eq, hi, "!") {
            eq += 1;
        }
        if self.typed() && self.at(eq, hi, ":") {
            eq = self.annotation_end(eq + 1, hi, false);
        }
        if eq + 1 >= hi || self.text(eq) != "=" || self.is_arrow(eq, hi) {
            return None;
        }
        let mut v = eq + 1;
        // (`async` at the end of a line is a name, and that of a parameter in
        // `async => 1`.)
        if self.text(v) == "async"
            && self.same_line(v + 1)
            && !self.in_longer_name(v)
            && !self.is_arrow(v + 1, hi)
        {
            v += 1;
        }
        if v >= hi {
            return None;
        }
        if self.text(v) == "function" && !self.in_longer_name(v) {
            let mut p = v + 1;
            if p < hi && self.text(p) == "*" {
                p += 1;
            }
            if p < hi && self.is_name(p) {
                p = self.name_end(p, hi);
            }
            if self.typed() && self.at(p, hi, "<") {
                p = self.angle_close(p, hi)? + 1;
            }
            if p >= hi || self.text(p) != "(" {
                return None;
            }
            let params = self.close_of(p).filter(|&x| x + 1 < hi)?;
            let mut open = params + 1;
            if self.typed() && self.text(open) == ":" {
                open = self.return_type_end(open, hi, false);
            }
            if open >= hi || self.text(open) != "{" {
                return None;
            }
            let close = self.close_of(open).filter(|&x| x < hi)?;
            // `function () {}()` is what the function returns, and so is
            // `function () {}.call(this)`, while `.bind(this)` is a function.
            if self.at(close + 1, hi, "(")
                || self.at(close + 1, hi, ".")
                    && ["call", "apply", "constructor"]
                        .iter()
                        .any(|name| self.at(close + 2, hi, name))
            {
                return None;
            }
            let end = self.semi_after(close, hi);
            self.push(out, name, SymbolKind::Function, "fn_expr", (start, end));
            // Continue at the value so a named function expression is found too,
            // with its `async`.
            return Some(eq + 1);
        }
        // Arrow: `(...) =>` or `x =>`.
        if self.typed() && self.text(v) == "<" {
            v = self.angle_close(v, hi)? + 1;
            if v >= hi {
                return None;
            }
        }
        let mut arrow = if self.text(v) == "(" {
            self.close_of(v).map(|p| p + 1)?
        } else if self.is_name(v) {
            self.name_end(v, hi)
        } else {
            return None;
        };
        if self.typed() && self.at(arrow, hi, ":") && self.text(v) == "(" {
            arrow = self.return_type_end(arrow, hi, true);
        }
        if !self.is_arrow(arrow, hi) {
            return None;
        }
        let body = arrow + 2;
        if body >= hi
            || matches!(self.text(body), ";" | "," | ")" | "]" | "}")
            || self.ends_expression(body, hi)
        {
            return None;
        }
        let end = if self.text(body) == "{" {
            let close = self.close_of(body).filter(|&x| x < hi)?;
            self.semi_after(close, hi)
        } else {
            self.expression_end(body, hi)?
        };
        self.push(out, name, SymbolKind::Function, "arrow_fn", (start, end));
        // Declarations inside the body must stay inside the arrow's span.
        self.scan(body, end + 1, out);
        Some(end + 1)
    }

    /// Code position of the `>` closing the generic list opened by `<` at
    /// `c` (groups skipped, the `>` of `=>` ignored); `None` at a `;`, a
    /// stray closer or the end of the range.
    ///
    /// Memoized ([`NestedEnds`]), so looking up every `<` of a long
    /// unclosed run (`type a = <` x 100k) stays linear.
    fn angle_close(&self, open: usize, hi: usize) -> Option<usize> {
        self.memos.angles.find(open, hi, |c| match self.text(c) {
            "<" => Step::Open,
            ">" if !(c > 0 && self.is_arrow(c - 1, hi)) => Step::Close,
            "(" | "[" | "{" => Step::Skip(self.close_of(c).filter(|&p| p < hi)),
            ";" | ")" | "]" | "}" => Step::Stop,
            _ => Step::Other,
        })
    }

    /// Whether the code token after `c` (before `hi`) is a name or a literal.
    fn word_follows(&self, c: usize, hi: usize) -> bool {
        c + 1 < hi
            && (self.text(c + 1) == "$"
                || matches!(
                    self.tok(c + 1).class,
                    TokenClass::Identifier | TokenClass::Keyword | TokenClass::Literal
                ))
    }

    /// Whether the word at `c` opens a statement rather than continuing a
    /// type: a statement word (not `import(...)`, an import type), or a
    /// contextual declaration word followed by a name. Never after `.`
    /// (`React.default`, `x.const` are property names).
    fn starts_statement(&self, c: usize, hi: usize) -> bool {
        let t = self.text(c);
        if is_operand_word(c, |k| self.tok(k)) || self.in_longer_name(c) {
            return false;
        }
        if STATEMENT_WORDS.contains(&t) {
            // A statement continues with a name, a literal, a binding
            // pattern or `*` (`export * from`, `import {`, `const [a]`,
            // `export = x`); anything else makes the word an operand
            // (`import.meta`, `import("m")`, `let)` as an identifier).
            if c + 1 >= hi {
                return true;
            }
            return self.word_follows(c, hi)
                || matches!(self.text(c + 1), "{" | "[" | "*")
                || (t == "export" && self.text(c + 1) == "=");
        }
        // `abstract new () => X` is a constructor type, not a declaration.
        if t == "abstract" && c + 1 < hi && self.text(c + 1) == "new" {
            return false;
        }
        // It stands on the line of what follows, else it is a name.
        DECLARATION_WORDS.contains(&t) && self.word_follows(c, hi) && self.same_line(c + 1)
    }

    /// Whether an expression (an arrow's expression body, a field
    /// initializer) cannot continue at `c` in TypeScript mode: a decorator,
    /// or a word that opens the next statement (`async` aside, which can
    /// start an async arrow). Stopping there keeps the expression's span out
    /// of the declaration the TypeScript pass starts at that word (#213).
    fn ends_expression(&self, c: usize, hi: usize) -> bool {
        self.ts
            && match self.text(c) {
                "@" => true,
                "async" => false,
                // (In `a => interface` it is a name.)
                "interface" => {
                    !matches!(self.text(c - 1), "=" | ">")
                        && !is_operand_word(c, |k| self.tok(k))
                        && !self.in_longer_name(c)
                        && self.word_follows(c, hi)
                        && self.same_line(c + 1)
                }
                _ => self.starts_statement(c, hi),
            }
    }

    /// Whether the word at `c` is the parameter in `type is T`, the return
    /// type of a function that checks it, and no `type is = T`.
    fn is_checked(&self, c: usize, hi: usize) -> bool {
        self.at(c + 1, hi, "is")
            && self.same_line(c + 1)
            && c + 2 < hi
            && match self.text(c + 2) {
                "=" | "." => false,
                "<" | "{" => self.same_line(c) && matches!(self.text(c - 1), ":" | "asserts"),
                _ => true,
            }
    }

    /// Whether the word of a type at `c`, where an operand is expected, is a
    /// name although it is one of [`TYPE_WORDS`]: a member's, a type's or a
    /// parameter's (`unique is T`, `asserts keyof`, `typeof infer`).
    fn is_type_name(&self, c: usize, hi: usize) -> bool {
        self.after_dot(c)
            || match self.text(c) {
                "typeof" | "new" => false,
                "is" | "as" | "in" | "extends" => true,
                "asserts" if !self.word_follows(c, hi) || !self.same_line(c + 1) => true,
                "unique" | "infer" if !self.word_follows(c, hi) => true,
                _ => {
                    self.is_checked(c, hi)
                        || self.same_line(c) && matches!(self.text(c - 1), "asserts" | "typeof")
                }
            }
    }

    /// Whether the `(` at `open` in a type starts the parameters of a function
    /// type, going by the first one: `(a: T)`, `(a, b)`, `({ a })`, `()`, not
    /// `(() => T)` or `(A | B)`.
    fn opens_parameters(&self, open: usize) -> bool {
        let hi = self.code.len();
        let first = open + 1;
        let end = match self.text(first) {
            ")" | "." => return true,
            "{" | "[" => match self.close_of(first) {
                Some(close) => close + 1,
                None => return false,
            },
            // The parser takes a modifier here, though it is an error.
            "public" | "private" | "protected" if self.is_ident(first + 1) => return true,
            _ => self.name_end(first, hi),
        };
        end > first && end < hi && matches!(self.text(end), ":" | "," | "?" | "=" | ")")
    }

    /// End of the type at `c` in this mode's language. `arrow`: it is an
    /// arrow function's return type.
    fn annotation_end(&self, c: usize, hi: usize, arrow: bool) -> usize {
        if self.ts {
            self.type_end(c, hi)
        } else {
            self.flow_type_end(c, hi, arrow)
        }
    }

    /// End of the return type whose `:` is at `colon`.
    fn return_type_end(&self, colon: usize, hi: usize, arrow: bool) -> usize {
        let end = self.annotation_end(colon + 1, hi, arrow);
        if self.ts {
            end
        } else {
            self.checks_end(end, hi)
        }
    }

    /// See [`type_end`]. Only TypeScript mode calls it (JavaScript mode reads
    /// Flow types with `flow_type_end`), so changes here leave the JavaScript
    /// extractor's output and version unchanged.
    fn type_end(&self, mut c: usize, hi: usize) -> usize {
        // Whether an operand is expected next, and whether the last operand
        // was a parameter list (so `=>` makes it a function type).
        let mut operand = true;
        let mut after_paren = false;
        while c < hi {
            if self.is_arrow(c, hi) {
                if !after_paren {
                    return c;
                }
                c += 2;
                operand = true;
                after_paren = false;
                continue;
            }
            let t = self.word(c);
            let new_line = c > 0 && self.tok(c).span.start_line > self.tok(c - 1).span.end_line;
            match t {
                // On a new line, those of the next statement or member.
                "[" | "<" | "+" | "-" if new_line && !operand => return c,
                "{" | "(" | "[" => {
                    if !operand && t != "[" {
                        return c;
                    }
                    let open = c;
                    match self.close_of(c).filter(|&p| p < hi) {
                        Some(p) => c = p + 1,
                        None => return c,
                    }
                    after_paren = t == "(" && self.opens_parameters(open);
                    operand = false;
                    continue;
                }
                // A generic argument list (`A<T>`) completes an operand; a
                // generic parameter list where an operand is expected
                // (`<const T>(x: T) => T`) leaves one still to come.
                "<" => match self.angle_close(c, hi) {
                    Some(p) => c = p + 1,
                    None => return c,
                },
                ";" | "," | ")" | "]" | "}" | "=" | ">" => return c,
                // A decorator opens the next declaration (#213).
                "@" => return c,
                // Reserved words that start a declaration, never a type: a
                // type stops before them, so it cannot end inside the
                // declaration (`type A = class B {}` must not give a type
                // span that partially overlaps the class, #145).
                // (Not a member's name, `typeof a.class`.)
                "class" | "function" | "enum" | "interface" if !self.after_dot(c) => return c,
                // Likewise a word that opens the next statement, which the
                // TypeScript pass folds into the next declaration's span
                // (`type A = B |\nexport class C {}`, #203).
                _ if !(operand && self.is_checked(c, hi)) && self.starts_statement(c, hi) => {
                    return c
                }
                "abstract" if operand && self.at(c + 1, hi, "new") => c += 1,
                // An import type, `import("./m")`: the call's group is the
                // operand.
                "import" if operand && c + 1 < hi && self.text(c + 1) == "(" => {
                    c += 1;
                    continue;
                }
                "|" | "&" | "?" | ":" | "." | "-" | "+" => {
                    c += 1;
                    operand = true;
                }
                // Before an operand (`keyof T`), or between two (`a is T`).
                _ if if operand {
                    TYPE_WORDS.contains(&t) && !self.is_type_name(c, hi)
                } else {
                    !new_line && matches!(t, "is" | "extends" | "as" | "in")
                } =>
                {
                    c += 1;
                    operand = true;
                }
                _ => {
                    if !operand {
                        return c;
                    }
                    c = self.name_end(c, hi).max(c + 1);
                    operand = false;
                }
            }
            after_paren = false;
        }
        c
    }

    /// Class body in TypeScript mode: methods (with or without a body) and
    /// fields, skipping decorators.
    fn ts_class_body(&self, lo: usize, hi: usize, out: &mut Vec<SymbolDecl>) {
        let mut c = lo;
        while c < hi {
            match self.text(c) {
                "@" => {
                    c = self.decorator_end(c, hi);
                    continue;
                }
                ";" | "," => {
                    c += 1;
                    continue;
                }
                // `type A = ...` / `type A<T> = ...` (not valid in a class,
                // but the TypeScript pass reads it as a type alias at any
                // depth): not a field `A`, whose initializer could end
                // somewhere other than the alias's type (#213).
                "type"
                    if c + 2 < hi
                        && self.same_line(c + 1)
                        && !self.in_longer_name(c)
                        && self.is_name(c + 1)
                        && ["=", "<"]
                            .iter()
                            .any(|t| self.at(self.name_end(c + 1, hi), hi, t)) =>
                {
                    // Nor does a member start within its type.
                    c = self.name_end(c + 1, hi);
                    let eq = match self.text(c) {
                        "<" => self.angle_close(c, hi).map(|close| close + 1),
                        _ => Some(c),
                    };
                    if let Some(eq) = eq.filter(|&eq| self.at(eq, hi, "=")) {
                        c = self.type_end(eq + 1, hi).max(eq + 1);
                    }
                    continue;
                }
                _ => {}
            }
            let (name, lang) = self.ts_modifiers(c, hi);
            if let Some(next) = self.ts_member(c, (name, lang), hi, out) {
                c = next;
                continue;
            }
            if name > c {
                // A start within the modifiers has the same name, and fails
                // the same way.
                c = name;
                continue;
            }
            c = match self.text(c) {
                "(" | "[" | "{" => self.group(c, hi, out),
                // The type of `[a: string]: T` or `[a](): T`.
                ":" => self.type_end(c + 1, hi),
                // The value of `[a] = b`, which can hold declarations.
                "=" => {
                    let end = self.field_end(c, hi);
                    self.scan(c + 1, end + 1, out);
                    end + 1
                }
                _ => self.name_end(c, hi).max(c + 1),
            };
        }
    }

    /// Where the name of the class member at `start` can be, after its
    /// modifiers, and the kind it has as a method.
    fn ts_modifiers(&self, start: usize, hi: usize) -> (usize, &'static str) {
        let mut lang = "method";
        let mut n = start;
        while n + 1 < hi {
            let w = self.text(n);
            if w == "*" || w == "#" {
                n += 1;
                continue;
            }
            // A modifier is followed by more of the member, not by what
            // follows a member name (`readonly: boolean` is a field). Only
            // `static` can be on a line before it.
            let ends_name = matches!(
                self.text(n + 1),
                "(" | ":" | "=" | ";" | "?" | "!" | "<" | "}" | ","
            ) || w != "static" && !self.same_line(n + 1);
            if TS_MODIFIERS.contains(&w) && !ends_name && !self.in_longer_name(n) {
                match w {
                    "get" => lang = "get",
                    "set" => lang = "set",
                    _ => {}
                }
                n += 1;
                continue;
            }
            break;
        }
        (n, lang)
    }

    /// One class member at `start`, with its name at `n`; returns where to
    /// continue.
    fn ts_member(
        &self,
        start: usize,
        (n, mut lang): (usize, &'static str),
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        if n >= hi || !self.is_name(n) {
            return None;
        }
        let mut p = self.name_end(n, hi);
        let constructor = p == n + 1 && self.text(n) == "constructor";
        if p < hi && matches!(self.text(p), "?" | "!") {
            p += 1;
        }
        let new_line = p >= hi || self.tok(p).span.start_line > self.tok(p - 1).span.end_line;
        let generic = !new_line && self.text(p) == "<";
        if generic {
            p = self.angle_close(p, hi)? + 1;
        }
        if p < hi && self.text(p) == "(" {
            let params = self.close_of(p).filter(|&x| x < hi)?;
            let mut q = params + 1;
            if q < hi && self.text(q) == ":" {
                q = self.type_end(q + 1, hi);
            }
            if constructor {
                lang = "constructor";
            }
            if q < hi && self.text(q) == "{" {
                let close = self.close_of(q).filter(|&x| x < hi)?;
                self.push(out, n, SymbolKind::Method, lang, (start, close));
                self.scan(q + 1, close, out);
                return Some(close + 1);
            }
            // A signature: abstract, overload or `declare`d.
            let end = if q < hi && self.text(q) == ";" {
                q
            } else {
                q - 1
            };
            self.push(out, n, SymbolKind::Method, lang, (start, end));
            return Some(end + 1);
        }
        if generic || !(new_line || matches!(self.text(p), ":" | "=" | ";" | "}")) {
            return None;
        }
        // A field, whose value can hold declarations.
        let mut q = p;
        if q < hi && self.text(q) == ":" {
            q = self.type_end(q + 1, hi);
        }
        let end = if q < hi && self.text(q) == "=" && !self.is_arrow(q, hi) {
            self.field_end(q, hi)
        } else if q < hi && self.text(q) == ";" {
            q
        } else {
            q - 1
        };
        self.push(out, n, SymbolKind::Variable, "field", (start, end));
        if q < end && self.text(q) == "=" {
            self.scan(q + 1, end + 1, out);
        }
        Some(end + 1)
    }

    /// Last token of a field initializer whose `=` is at `eq`: through a `;`
    /// at this level, or up to the end of the line it ends on (a closer of
    /// the class body ends it too).
    fn field_end(&self, eq: usize, hi: usize) -> usize {
        let mut last = eq;
        let mut c = eq + 1;
        while c < hi {
            match self.text(c) {
                ";" => return c,
                ")" | "]" | "}" => return last,
                "(" | "[" | "{" => {
                    let Some(close) = self.close_of(c).filter(|&x| x < hi) else {
                        return last;
                    };
                    last = close;
                    c = close + 1;
                    continue;
                }
                _ if self.ends_expression(c, hi) => return last,
                _ => {}
            }
            if c > eq + 1 && !self.line_goes_on(last, c) {
                return last;
            }
            last = c;
            c += 1;
        }
        last
    }

    /// Whether an expression goes on from its token `last` to `c`: a line break
    /// ends it unless the next line continues it (`.then(...)`, `? a : b`,
    /// `+ x`, `, b = c`) or this line ends in an operator (or a `,`).
    fn line_goes_on(&self, last: usize, c: usize) -> bool {
        let (a, b) = (self.tok(last), self.tok(c));
        b.span.start_line <= a.span.end_line
            || a.text == ","
            || b.class == TokenClass::Operator
            || b.text.starts_with(['.', '?', ':', ','])
            || a.class == TokenClass::Operator && !self.ends_in_operator(last)
    }

    /// Whether the operator at `c` ends an expression: `a++`, `a!`, `<b/>`.
    fn ends_in_operator(&self, c: usize) -> bool {
        self.glued(c)
            && match self.text(c) {
                "!" => {
                    // (`a!!` is one too.)
                    let mut operand = c - 1;
                    while self.text(operand) == "!" && self.glued(operand) {
                        operand -= 1;
                    }
                    self.ends_operand(operand)
                }
                t @ ("+" | "-") => {
                    self.text(c - 1) == t
                        && c > 1
                        && self.same_line(c - 1)
                        && self.ends_operand(c - 2)
                }
                ">" => self.text(c - 1) == "/",
                _ => false,
            }
    }

    /// Whether an operand ends at `c`, so that a `!` or `++` after it is a
    /// postfix one: not in `a &&!`, `=!` or `return!`.
    fn ends_operand(&self, c: usize) -> bool {
        match self.tok(c).class {
            TokenClass::Literal => true,
            TokenClass::Identifier | TokenClass::Keyword => {
                self.after_dot(c)
                    || self.in_longer_name(c)
                    || !OPERAND_WORDS.contains(&self.text(c))
            }
            _ => matches!(self.text(c), ")" | "]" | "}" | "$"),
        }
    }

    /// `close`, or the `;` right after it.
    fn semi_after(&self, close: usize, hi: usize) -> usize {
        if close + 1 < hi && self.text(close + 1) == ";" {
            close + 1
        } else {
            close
        }
    }

    /// Last token of an arrow's expression body starting at `c`: up to a `;`
    /// (included) or `,` at this level, a closer of the enclosing group, or
    /// the end of the line the expression ends on.
    fn expression_end(&self, mut c: usize, hi: usize) -> Option<usize> {
        let mut last = c;
        let mut visited = Vec::new();
        while c < hi {
            // Where a scan went on and then failed, any other does.
            let failed = |c| memo_on() && self.memos.endless.borrow().contains(&(c, hi));
            match self.text(c) {
                ";" => return Some(c),
                "," | ")" | "]" | "}" => return Some(last),
                "(" | "[" | "{" => {
                    let Some(close) = self.close_of(c).filter(|&x| x < hi) else {
                        let mut endless = self.memos.endless.borrow_mut();
                        endless.extend(visited.into_iter().map(|c| (c, hi)));
                        return None;
                    };
                    last = close;
                    c = close + 1;
                    continue;
                }
                _ if self.ends_expression(c, hi) => return Some(last),
                _ => {}
            }
            if c > last && !self.line_goes_on(last, c) {
                return Some(last);
            }
            if failed(c) {
                let mut endless = self.memos.endless.borrow_mut();
                endless.extend(visited.into_iter().map(|c| (c, hi)));
                return None;
            }
            visited.push(c);
            last = c;
            c += 1;
        }
        Some(last)
    }
}

/// End of the name at `c`, `tok` giving the tokens before `hi`: the tokenizer
/// splits `$a`, `a$b` and `a$1`. `c` if none is there.
pub fn name_end<'a>(c: usize, hi: usize, tok: impl Fn(usize) -> &'a TokenDecl) -> usize {
    let mut end = c;
    while end < hi && (end == c || tok(end - 1).span.end == tok(end).span.start) {
        let t = tok(end);
        let part = match t.class {
            TokenClass::Identifier | TokenClass::Keyword => true,
            TokenClass::Literal => {
                end > c && t.text.starts_with(|c: char| c.is_ascii_digit()) && !t.text.contains('.')
            }
            _ => t.text == "$",
        };
        if !part {
            break;
        }
        end += 1;
    }
    end
}

/// Whether the word at `c` is only a part of a name with a `$`, as in
/// `class$1` or `$class`: `tok` gives the tokens before `hi`.
pub fn in_longer_name<'a>(c: usize, hi: usize, tok: impl Fn(usize) -> &'a TokenDecl) -> bool {
    let glued = |a: usize, b: usize| tok(a).span.end == tok(b).span.start;
    if !matches!(tok(c).class, TokenClass::Identifier | TokenClass::Keyword) {
        return false;
    }
    c > 0 && tok(c - 1).text == "$" && glued(c - 1, c)
        || c + 1 < hi && tok(c + 1).text == "$" && glued(c, c + 1)
}

/// Whether the token at `c` is a member's name, `tok` giving the tokens: it
/// follows a `.` that is not the end of a `...`. A `.` at the end of the line
/// before is more likely one of a sentence (JSX text) or of unfinished code.
fn is_member_name<'a>(c: usize, tok: impl Fn(usize) -> &'a TokenDecl) -> bool {
    // `a.#class`.
    let private = c > 0 && tok(c - 1).text == "#" && tok(c - 1).span.end == tok(c).span.start;
    let c = c - usize::from(private);
    c > 0
        && tok(c - 1).text == "."
        && tok(c - 1).span.end_line == tok(c).span.start_line
        && !(c > 1 && tok(c - 2).text == ".")
}

/// Whether the word at `c` is an operand in TypeScript, whatever it says: a
/// member's name, or on the line of a word that needs one (`[1] as const`,
/// `new import(...)`, `typeof let`), or a modifier in `<const T>`.
pub fn is_operand_word<'a>(c: usize, tok: impl Fn(usize) -> &'a TokenDecl) -> bool {
    if is_member_name(c, &tok) {
        return true;
    }
    c > 0
        && match tok(c - 1).text.as_str() {
            "<" => true,
            "as" | "satisfies" | "new" | "typeof" | "keyof" | "is" => {
                tok(c - 1).span.end_line == tok(c).span.start_line
            }
            _ => false,
        }
}

/// Whether the scan memos are consulted. Tests switch them off to compare
/// against the plain forward scans; always on outside tests.
fn memo_on() -> bool {
    #[cfg(test)]
    return tests::MEMO.with(std::cell::Cell::get);
    #[cfg(not(test))]
    true
}

#[cfg(test)]
mod tests;
