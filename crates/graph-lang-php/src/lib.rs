//! PHP extractor: a token-stream scanner, not a parser.
//!
//! Only the code inside `<?php ... ?>`, `<?= ... ?>` and `<? ... ?>` is
//! PHP; [`lex`] tokenizes the text around it as markup and finds strings
//! (with their interpolations), heredocs, comments and variables itself, so
//! a quote or brace in one never derails the scan. Blocks are braces,
//! matched over the code tokens as `graph_core::scan::close_table` does
//! (the text outside the tags left out, so a block may span it and a brace
//! in it closes nothing).
//!
//! | PHP | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `namespace A\B;` (to the next `namespace` or the end) / `namespace A\B { ... }` | Module | `namespace` |
//! | `class` (also `abstract`, `final`, `readonly`) | Type | `class` |
//! | `interface` / `trait` / `enum` | Type | `interface` / `trait` / `enum` |
//! | `case A;` in an enum | Constant | `case` |
//! | `function` outside a type | Function | `function` |
//! | `function` in a type (`__construct`: `constructor`) | Method | `method` / `constructor` |
//! | a property (`public int $x`, `var $x`, `static $x`; each of `$a, $b`), a promoted constructor parameter | Variable | `property` |
//! | `const A = 1` (each of `A = 1, B = 2`), in a type or outside | Constant | `const` |
//! | `define('A', ...)` | Constant | `define` |
//!
//! Keywords are matched in any case. A declaration spans from its first
//! attribute (`#[...]`) or modifier through the `}` of its body, or through
//! the last token before its `;`. A property is named without its `$`; a
//! namespace as written (`A\B`); a `define` by its string.
//!
//! The statements of a named function's or method's body are scanned as
//! other blocks are (`if (!function_exists('f')) { ... }`, bare blocks,
//! `namespace { }`): a function or class declared there is a symbol, and so
//! are the members of an anonymous class at statement level (`return new
//! class extends Migration { ... }`, also inside a method), though the
//! class itself is not. The braced body of a closure (`function () { ... }`)
//! is not scanned, and parenthesized and bracketed groups are skipped, so
//! closures and anonymous classes passed as arguments give nothing. An
//! arrow function has no block of its own: the members of the class in
//! `$g = fn($a) => new class { public $z; };` are symbols like those of
//! any statement-level `new class`. A word next to a `\` is a name segment
//! (`\App\Interface\Bar`; `\define('A', 1)` is still the global `define`), and `enum` and `define` may name a type
//! (`public Enum $status`). Blocks nested more than [`MAX_DEPTH`] deep are
//! not scanned. Unbalanced braces do not set `has_errors` (the scanner
//! resynchronizes); an unterminated string, heredoc or block comment does,
//! and the file then gets tokens only.
use graph_core::scan::{mark_keywords_ignore_case, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;

pub struct PhpExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` and `/*` left to the lexer.
pub const PHP_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "namespace",
    "class",
    "interface",
    "trait",
    "enum",
    "case",
    "function",
    "method",
    "constructor",
    "property",
    "const",
    "define",
];

/// PHP's reserved words (matched in any case).
const KEYWORDS: &[&str] = &[
    "abstract",
    "and",
    "array",
    "as",
    "break",
    "callable",
    "case",
    "catch",
    "class",
    "clone",
    "const",
    "continue",
    "declare",
    "default",
    "do",
    "echo",
    "else",
    "elseif",
    "empty",
    "enddeclare",
    "endfor",
    "endforeach",
    "endif",
    "endswitch",
    "endwhile",
    "extends",
    "false",
    "final",
    "finally",
    "fn",
    "for",
    "foreach",
    "function",
    "global",
    "goto",
    "if",
    "implements",
    "include",
    "include_once",
    "instanceof",
    "insteadof",
    "interface",
    "isset",
    "list",
    "match",
    "namespace",
    "new",
    "null",
    "or",
    "print",
    "private",
    "protected",
    "public",
    "readonly",
    "require",
    "require_once",
    "return",
    "static",
    "switch",
    "throw",
    "trait",
    "true",
    "try",
    "unset",
    "use",
    "var",
    "while",
    "xor",
    "yield",
];

/// Nesting depth past which blocks are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

/// Tokens (a bracketed group counts as one) a header may take between a
/// declaration's name and its body: a class's `extends` / `implements`
/// lists, a function's return type.
const HEADER: usize = 256;

/// Tokens a property's or constant's type may take before its name.
const TYPE: usize = 32;

impl Extractor for PhpExtractor {
    fn language(&self) -> &str {
        "php"
    }

    fn extensions(&self) -> &[&str] {
        &["php", "phtml"]
    }

    fn version(&self) -> String {
        format!("php-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let lexed = lex::tokenize(source);
        let mut tokens = lexed.tokens;
        let view = View::new(source, &tokens, &lexed.vars, &lexed.outside);
        let symbols = if lexed.error {
            Vec::new()
        } else {
            symbols(&tokens, &view)
        };
        // A variable's name (`$class`), a member (`->list`, `::class`) and
        // a word of the text outside the tags are no keywords.
        let plain = view.plain;
        mark_keywords_ignore_case(&mut tokens, KEYWORDS, |_, i| plain[i]);
        Extraction {
            symbols,
            tokens,
            has_errors: lexed.error,
        }
    }
}

/// A word the scanner acts on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kw {
    None,
    Namespace,
    Class,
    Interface,
    Trait,
    Enum,
    Function,
    Const,
    Case,
    Use,
    New,
    Define,
    Extends,
    Implements,
    /// `abstract`, `final`.
    Modifier,
    /// `public`, `protected`, `private`, `readonly`, `static`, `var`: with
    /// one of these a typed variable in a type's body is a property.
    Member,
}

fn keyword(text: &str) -> Kw {
    const TABLE: &[(&str, Kw)] = &[
        ("namespace", Kw::Namespace),
        ("class", Kw::Class),
        ("interface", Kw::Interface),
        ("trait", Kw::Trait),
        ("enum", Kw::Enum),
        ("function", Kw::Function),
        ("const", Kw::Const),
        ("case", Kw::Case),
        ("use", Kw::Use),
        ("new", Kw::New),
        ("define", Kw::Define),
        ("extends", Kw::Extends),
        ("implements", Kw::Implements),
        ("abstract", Kw::Modifier),
        ("final", Kw::Modifier),
        ("public", Kw::Member),
        ("protected", Kw::Member),
        ("private", Kw::Member),
        ("readonly", Kw::Member),
        ("static", Kw::Member),
        ("var", Kw::Member),
    ];
    TABLE
        .iter()
        .find(|(w, _)| w.eq_ignore_ascii_case(text))
        .map_or(Kw::None, |&(_, k)| k)
}

/// The code tokens of a file as the scanner reads them.
struct View<'a> {
    src: &'a str,
    /// Indices of the code tokens: no comments, nothing outside the tags.
    /// A name is one position: adjacent identifier tokens and tokens of
    /// characters outside ASCII, every one of which is a name character in
    /// PHP (`TwigTestTokenParser_§` is two tokens and one name). This is
    /// the first token of each position.
    code: Vec<usize>,
    /// Per code position: its last token.
    last: Vec<usize>,
    /// Per code position: it is a name (or a keyword), not a variable's.
    word: Vec<bool>,
    /// Per code position: its keyword, if it can be one.
    kw: Vec<Kw>,
    /// Per code position: for the `$` of a named variable, the byte offset
    /// its name ends at; 0 otherwise.
    var_end: Vec<usize>,
    /// Per token: it is no keyword (a variable's name, a member name, text
    /// outside the tags).
    plain: Vec<bool>,
}

impl<'a> View<'a> {
    fn new(
        src: &'a str,
        tokens: &[TokenDecl],
        vars: &[(usize, usize)],
        outside: &[(usize, usize)],
    ) -> Self {
        let mut code: Vec<usize> = Vec::with_capacity(tokens.len());
        let mut last: Vec<usize> = Vec::with_capacity(tokens.len());
        let mut word: Vec<bool> = Vec::with_capacity(tokens.len());
        // Per code position: it is made of name tokens.
        let mut runs: Vec<bool> = Vec::with_capacity(tokens.len());
        let mut kw = Vec::with_capacity(tokens.len());
        let mut var_end = Vec::with_capacity(tokens.len());
        let mut plain = vec![false; tokens.len()];
        let (mut v, mut o) = (0, 0);
        for (i, t) in tokens.iter().enumerate() {
            let s = t.span.start as usize;
            while o < outside.len() && outside[o].1 <= s {
                o += 1;
            }
            if outside.get(o).is_some_and(|r| r.0 <= s) {
                plain[i] = true;
                continue;
            }
            if t.class == TokenClass::Comment {
                continue;
            }
            while v < vars.len() && vars[v].1 <= s {
                v += 1;
            }
            let var = vars.get(v).filter(|r| r.0 <= s);
            let namey = t.class == TokenClass::Identifier
                || !matches!(t.class, TokenClass::Literal | TokenClass::Comment)
                    && !t.text.is_empty()
                    && !t.text.chars().any(|c| c.is_ascii());
            // The next token of the name before it.
            if let (true, Some(true), Some(&l)) = (namey, runs.last(), last.last()) {
                if tokens[l].span.end == t.span.start {
                    // The name's first token and this one are no
                    // keywords; those between were marked as they joined
                    // (marking the whole run each time would be quadratic).
                    if let Some(flag) = code.last().and_then(|&f| plain.get_mut(f)) {
                        *flag = true;
                    }
                    plain[i] = true;
                    if let (Some(k), Some(e)) = (kw.last_mut(), last.last_mut()) {
                        *k = Kw::None;
                        *e = i;
                    }
                    continue;
                }
            }
            runs.push(namey);
            // `->name`, `?->name`, `::name`: the two tokens before it.
            let member = code.len() >= 2 && {
                let a = &tokens[code[code.len() - 2]];
                let b = &tokens[code[code.len() - 1]];
                a.span.end == b.span.start
                    && matches!((a.text.as_str(), b.text.as_str()), ("-", ">") | (":", ":"))
            };
            let is_word = t.class == TokenClass::Identifier && var.is_none() && !member;
            plain[i] = !is_word;
            kw.push(if is_word { keyword(&t.text) } else { Kw::None });
            // A name may start with a character outside ASCII (`©`).
            word.push(namey && var.is_none());
            last.push(i);
            var_end.push(match var {
                Some(r) if r.0 == s => r.1,
                _ => 0,
            });
            code.push(i);
        }
        // A word directly before or after a `\` is a segment of a name
        // (`\App\Interface\Bar`, `namespace\Base`), not a keyword. (The
        // relative-name `namespace` keeps its token class.)
        for c in 0..code.len() {
            let t = &tokens[code[c]];
            if t.text != "\\" || t.class == TokenClass::Literal {
                continue;
            }
            // Whether a name ends at this `\`: without one it leads a
            // fully qualified name.
            let mut qualifies = false;
            if let Some((&p, &e)) = c.checked_sub(1).and_then(|p| code.get(p).zip(last.get(p))) {
                if tokens[e].span.end == t.span.start {
                    qualifies = word[c - 1];
                    kw[c - 1] = Kw::None;
                    if !tokens[p].text.eq_ignore_ascii_case("namespace") {
                        plain[p] = true;
                    }
                }
            }
            if let Some(&n) = code.get(c + 1) {
                if tokens[n].span.start == t.span.end {
                    // `\define('A', 1)` is the global function, whatever
                    // the namespace; `Foo\define(...)` is another one. (A
                    // `\` after it clears it as the word before that.)
                    if qualifies || kw[c + 1] != Kw::Define {
                        kw[c + 1] = Kw::None;
                    }
                    plain[n] = true;
                }
            }
        }
        View {
            src,
            code,
            last,
            word,
            kw,
            var_end,
            plain,
        }
    }
}

/// Symbols in PHP tokens (as produced by [`lex::tokenize`]).
fn symbols(tokens: &[TokenDecl], view: &View) -> Vec<SymbolDecl> {
    let mut s = Scanner {
        tokens,
        view,
        closes: close_table(tokens, &view.code),
        out: Vec::new(),
        depth: 0,
    };
    s.body(0, view.code.len(), Ctx::File { top: true });
    s.out
}

/// For every code position, the code position of the delimiter closing it:
/// `graph_core::scan::close_table` over the code tokens only (literals
/// skipped; a mismatched closer leaves every delimiter open at that point
/// unclosed).
fn close_table(tokens: &[TokenDecl], code: &[usize]) -> Vec<Option<usize>> {
    let mut out = vec![None; code.len()];
    let mut stack: Vec<(usize, &str)> = Vec::new();
    for (c, &i) in code.iter().enumerate() {
        let t = &tokens[i];
        if t.class == TokenClass::Literal {
            continue;
        }
        match t.text.as_str() {
            "(" => stack.push((c, ")")),
            "[" => stack.push((c, "]")),
            "{" => stack.push((c, "}")),
            close @ (")" | "]" | "}") => match stack.pop() {
                Some((open, want)) if want == close => out[open] = Some(c),
                _ => stack.clear(),
            },
            _ => {}
        }
    }
    out
}

/// What encloses a body.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    /// The file, a namespace or a block: `function` is a Function. `top`
    /// at file level, where `namespace` declares.
    File { top: bool },
    /// A class, interface or trait: `function` is a Method.
    Type,
    /// An enum: also `case`.
    Enum,
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    view: &'a View<'a>,
    /// [`close_table`] of the code tokens.
    closes: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    depth: usize,
}

impl<'a> Scanner<'a> {
    fn tok(&self, c: usize) -> &'a TokenDecl {
        &self.tokens[self.view.code[c]]
    }

    /// The last token of position `c` (the same as [`Self::tok`] but for
    /// a name of several tokens).
    fn last_tok(&self, c: usize) -> &'a TokenDecl {
        &self.tokens[self.view.last[c]]
    }

    fn text(&self, c: usize) -> &'a str {
        let (first, last) = (self.tok(c), self.last_tok(c));
        if self.view.code[c] == self.view.last[c] {
            return &first.text;
        }
        self.view
            .src
            .get(first.span.start as usize..last.span.end as usize)
            .unwrap_or(&first.text)
    }

    fn kw(&self, c: usize) -> Kw {
        self.view.kw[c]
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        self.last_tok(a).span.end == self.tok(b).span.start
    }

    /// The `$` of a named variable at `c`.
    fn is_var(&self, c: usize) -> bool {
        self.view.var_end[c] > 0
    }

    /// The name (without `$`) of the variable at `c`.
    fn var_name(&self, c: usize) -> &'a str {
        let start = self.tok(c).span.end as usize;
        self.view.src.get(start..self.view.var_end[c]).unwrap_or("")
    }

    /// A bare word (a name or keyword, not a variable's name) at `c`.
    fn is_word(&self, c: usize) -> bool {
        self.view.word[c] && !(c > 0 && self.is_var(c - 1) && self.adjacent(c - 1, c))
    }

    fn close(&self, c: usize, hi: usize) -> Option<usize> {
        self.closes[c].filter(|&x| x < hi)
    }

    fn push(&mut self, name: &str, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        if name.is_empty() {
            return;
        }
        self.out.push(SymbolDecl::new(
            name.to_string(),
            kind,
            Some(lang.to_string()),
            span_between(&self.tok(first).span, &self.last_tok(last).span),
        ));
    }

    fn body(&mut self, lo: usize, hi: usize, ctx: Ctx) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, ctx);
        self.depth -= 1;
    }

    /// Declarations in code positions `[lo, hi)`.
    fn body_inner(&mut self, lo: usize, hi: usize, ctx: Ctx) {
        let in_type = matches!(ctx, Ctx::Type | Ctx::Enum);
        let mut c = lo;
        while c < hi {
            match self.text(c) {
                "(" | "[" => {
                    c = self.close(c, hi).map_or(c + 1, |x| x + 1);
                    continue;
                }
                "{" => {
                    let close = self.close(c, hi);
                    if let (Some(close), false) = (close, in_type) {
                        self.body(c + 1, close, Ctx::File { top: false });
                    }
                    c = close.map_or(c + 1, |x| x + 1);
                    continue;
                }
                _ => {}
            }
            // Attributes and modifiers, then the declaring keyword at `p`.
            let (p, member) = self.prefix(c, hi);
            if p >= hi {
                break;
            }
            let next = match self.kw(p) {
                // After a modifier or an attribute neither declares.
                Kw::Namespace if ctx == (Ctx::File { top: true }) => {
                    if p == c {
                        self.namespace(p, hi)
                    } else {
                        Some(p + 1)
                    }
                }
                Kw::Class | Kw::Interface | Kw::Trait => self.type_decl(c, p, hi),
                // `enum` is contextual: where it declares nothing it may be
                // a property's type (`public Enum $status;`).
                Kw::Enum => match self.type_decl(c, p, hi) {
                    None if in_type && member => self.properties(c, p, hi),
                    next => next,
                },
                Kw::Function => Some(self.function(c, p, hi, in_type)),
                Kw::Const => self.constants(c, p, hi),
                Kw::Case if ctx == Ctx::Enum => self.case(c, p, hi),
                Kw::Use => Some(self.use_end(p, hi)),
                Kw::New if !in_type => self.anonymous_class(p, hi),
                Kw::Define if !in_type => {
                    if p == c {
                        self.define(p, hi)
                    } else {
                        Some(p + 1)
                    }
                }
                _ if in_type && member => self.properties(c, p, hi),
                _ => None,
            };
            // A prefix that led nowhere is not walked again: go on at its
            // end.
            c = next.unwrap_or(if p > c { p } else { c + 1 });
        }
    }

    /// Attributes (`#[...]`) and modifiers from `c`: the position after
    /// them, and whether one makes a member (`public`, `static`, ...).
    fn prefix(&self, c: usize, hi: usize) -> (usize, bool) {
        let mut k = c;
        let mut member = false;
        while k < hi {
            if self.text(k) == "#" && k + 1 < hi && self.text(k + 1) == "[" {
                match self.close(k + 1, hi) {
                    Some(x) => k = x + 1,
                    None => break,
                }
                continue;
            }
            match self.kw(k) {
                Kw::Modifier => k += 1,
                Kw::Member => {
                    member = true;
                    k += 1;
                    // Asymmetric visibility: `private(set)`.
                    if k + 2 < hi
                        && self.text(k) == "("
                        && self.text(k + 1).eq_ignore_ascii_case("set")
                        && self.text(k + 2) == ")"
                    {
                        k += 3;
                    }
                }
                _ => break,
            }
        }
        (k, member)
    }

    /// `A\B\C` from `k` (adjacent words and `\`): the name's byte range end
    /// position (code position after it).
    fn qualified(&self, k: usize, hi: usize) -> Option<(&'a str, usize)> {
        if k >= hi || !self.is_word(k) {
            return None;
        }
        let mut last = k;
        while last + 2 < hi
            && self.text(last + 1) == "\\"
            && self.is_word(last + 2)
            && self.adjacent(last, last + 1)
            && self.adjacent(last + 1, last + 2)
        {
            last += 2;
        }
        let (a, b) = (
            self.tok(k).span.start as usize,
            self.last_tok(last).span.end as usize,
        );
        Some((self.view.src.get(a..b)?, last + 1))
    }

    /// Whether `c` ends a statement: `;` or a closing tag.
    fn ends_statement(&self, c: usize) -> bool {
        matches!(self.text(c), ";" | "?>")
    }

    /// `namespace A\B;` / `namespace A\B { ... }` / `namespace { ... }` at
    /// `p`; returns where to go on.
    fn namespace(&mut self, p: usize, hi: usize) -> Option<usize> {
        let (name, k) = match self.qualified(p + 1, hi) {
            Some((name, k)) => (name, k),
            None => ("", p + 1),
        };
        if k >= hi {
            return None;
        }
        if self.text(k) == "{" {
            let close = self.close(k, hi)?;
            self.push(name, SymbolKind::Module, "namespace", p, close);
            self.body(k + 1, close, Ctx::File { top: false });
            return Some(close + 1);
        }
        if name.is_empty() || !self.ends_statement(k) {
            return None;
        }
        // To the next `namespace` declaration at this level.
        let mut e = k + 1;
        while e < hi {
            if self.kw(e) == Kw::Namespace && e + 1 < hi && self.text(e + 1) != "\\" {
                break;
            }
            e = match self.text(e) {
                "(" | "[" | "{" => self.close(e, hi).map_or(e + 1, |x| x + 1),
                _ => e + 1,
            };
        }
        self.push(name, SymbolKind::Module, "namespace", p, e - 1);
        self.body(k + 1, e, Ctx::File { top: false });
        Some(e)
    }

    /// The `{` of a body within [`HEADER`] steps of `k` (a parenthesized or
    /// bracketed group is one step), or the `;` / `?>` that ends a
    /// declaration without one: its position and whether it is a `{`.
    fn header_end(&self, mut k: usize, hi: usize) -> Option<(usize, bool)> {
        for _ in 0..HEADER {
            if k >= hi {
                return None;
            }
            // A declaration starts: the header before it has no body.
            if matches!(
                self.kw(k),
                Kw::Class | Kw::Interface | Kw::Trait | Kw::Function | Kw::Const | Kw::Namespace
            ) {
                return None;
            }
            match self.text(k) {
                "{" => return Some((k, true)),
                ";" | "?>" => return Some((k, false)),
                "}" | ")" | "]" => return None,
                "(" | "[" => k = self.close(k, hi)? + 1,
                _ => k += 1,
            }
        }
        None
    }

    /// A class, interface, trait or enum starting at `start` with its
    /// keyword at `p`.
    fn type_decl(&mut self, start: usize, p: usize, hi: usize) -> Option<usize> {
        let n = p + 1;
        if n >= hi || !self.is_word(n) || matches!(self.kw(n), Kw::Extends | Kw::Implements) {
            return None;
        }
        let (lang, ctx) = match self.kw(p) {
            Kw::Class => ("class", Ctx::Type),
            Kw::Interface => ("interface", Ctx::Type),
            Kw::Trait => ("trait", Ctx::Type),
            _ => {
                // `enum` is a word like any other unless a name and a body,
                // a backing type or `implements` follow.
                let after = n + 1;
                let header = after < hi
                    && (matches!(self.text(after), "{" | ":") || self.kw(after) == Kw::Implements);
                if !header {
                    return None;
                }
                ("enum", Ctx::Enum)
            }
        };
        let (open, true) = self.header_end(n + 1, hi)? else {
            return None;
        };
        let close = self.close(open, hi)?;
        self.push(self.text(n), SymbolKind::Type, lang, start, close);
        self.body(open + 1, close, ctx);
        Some(close + 1)
    }

    /// `new class ... { ... }` at `p`: its members.
    fn anonymous_class(&mut self, p: usize, hi: usize) -> Option<usize> {
        let (q, _) = self.prefix(p + 1, hi);
        if q >= hi || self.kw(q) != Kw::Class {
            return None;
        }
        let (open, true) = self.header_end(q + 1, hi)? else {
            return None;
        };
        let close = self.close(open, hi)?;
        self.body(open + 1, close, Ctx::Type);
        Some(close + 1)
    }

    /// A function, method or closure starting at `start` with `function`
    /// at `p`; returns where to go on (after its body; a named one's
    /// body is scanned for what its statements declare, a closure's is
    /// not).
    fn function(&mut self, start: usize, p: usize, hi: usize, in_type: bool) -> usize {
        let mut n = p + 1;
        if n < hi && self.text(n) == "&" {
            n += 1;
        }
        let named = n + 1 < hi && self.is_word(n) && self.text(n + 1) == "(";
        let params = if named { n + 1 } else { n };
        if params >= hi || self.text(params) != "(" {
            return p + 1;
        }
        let Some((end, block)) = self.header_end(params, hi) else {
            return p + 1;
        };
        let last = if block {
            match self.close(end, hi) {
                Some(close) => close,
                None => return p + 1,
            }
        } else {
            end - 1
        };
        if !named {
            // A closure: skipped with its body.
            return last + 1;
        }
        let name = self.text(n);
        if in_type {
            let ctor = name.eq_ignore_ascii_case("__construct");
            let lang = if ctor { "constructor" } else { "method" };
            self.push(name, SymbolKind::Method, lang, start, last);
            if let (true, Some(close)) = (ctor, self.close(params, hi)) {
                self.promoted(params + 1, close);
            }
        } else {
            self.push(name, SymbolKind::Function, "function", start, last);
        }
        if block {
            // What its statements declare: a conditional function or
            // class, the members of `return new class { ... };`.
            self.body(end + 1, last, Ctx::File { top: false });
        }
        last + 1
    }

    /// The `,` (or `hi`) ending the list element starting at `k`, groups
    /// skipped.
    fn element_end(&self, mut k: usize, hi: usize) -> usize {
        while k < hi {
            match self.text(k) {
                "," => return k,
                "(" | "[" | "{" => k = self.close(k, hi).map_or(k + 1, |x| x + 1),
                _ => k += 1,
            }
        }
        hi
    }

    /// The variable a type leads to from `k`, within [`TYPE`] tokens:
    /// names, `?`, `|`, `&`, `\` and parentheses may come before it.
    fn typed_var(&self, k: usize, hi: usize) -> Option<usize> {
        (k..hi.min(k + TYPE))
            .find(|&j| {
                // `enum` and `define` are no reserved words: a class may
                // have either name.
                !(self.is_word(j) && matches!(self.kw(j), Kw::None | Kw::Enum | Kw::Define)
                    || matches!(self.text(j), "?" | "|" | "&" | "\\" | "(" | ")"))
            })
            .filter(|&j| self.is_var(j))
    }

    /// The parameters in `[lo, close)` of a constructor that declare
    /// properties: those with a visibility or `readonly`.
    fn promoted(&mut self, lo: usize, close: usize) {
        let mut p = lo;
        while p < close {
            let end = self.element_end(p, close);
            let (k, member) = self.prefix(p, end);
            if let (true, Some(v)) = (member, self.typed_var(k, end)) {
                self.push(
                    self.var_name(v),
                    SymbolKind::Variable,
                    "property",
                    p,
                    end - 1,
                );
            }
            p = end + 1;
        }
    }

    /// Properties `[modifiers] [type] $a [= ...], $b;` starting at `start`,
    /// their type at `p`.
    fn properties(&mut self, start: usize, p: usize, hi: usize) -> Option<usize> {
        let mut v = self.typed_var(p, hi)?;
        let mut first = start;
        loop {
            // This declarator: to its `,`, the `;` or the `}` of its hooks.
            let mut k = v + 1;
            let mut hooks = None;
            while k < hi {
                match self.text(k) {
                    "," | ";" | "?>" | "}" | ")" | "]" => break,
                    "{" => match self.close(k, hi) {
                        Some(x) => {
                            hooks = Some(x);
                            break;
                        }
                        None => k += 1,
                    },
                    "(" | "[" => k = self.close(k, hi).map_or(k + 1, |x| x + 1),
                    _ => k += 1,
                }
            }
            let last = hooks.unwrap_or(k - 1);
            self.push(
                self.var_name(v),
                SymbolKind::Variable,
                "property",
                first,
                last,
            );
            if hooks.is_some() {
                return Some(last + 1);
            }
            if k + 1 < hi && self.text(k) == "," && self.is_var(k + 1) {
                v = k + 1;
                first = v;
                continue;
            }
            return Some(if k < hi && self.ends_statement(k) {
                k + 1
            } else {
                k
            });
        }
    }

    /// `const [type] A = 1, B = 2;` starting at `start` with `const` at
    /// `p`.
    fn constants(&mut self, start: usize, p: usize, hi: usize) -> Option<usize> {
        // The name: the word before the `=`, after an optional type.
        let eq = (p + 1..hi.min(p + 1 + TYPE)).find(|&j| {
            !(self.is_word(j) || matches!(self.text(j), "?" | "|" | "&" | "\\" | "(" | ")"))
        })?;
        if self.text(eq) != "=" || eq < p + 2 || !self.is_word(eq - 1) {
            return None;
        }
        let mut name = eq - 1;
        let mut first = start;
        loop {
            let mut k = name + 2;
            while k < hi {
                match self.text(k) {
                    "," | ";" | "?>" | "}" | ")" | "]" => break,
                    "(" | "[" | "{" => k = self.close(k, hi).map_or(k + 1, |x| x + 1),
                    _ => k += 1,
                }
            }
            self.push(self.text(name), SymbolKind::Constant, "const", first, k - 1);
            if k + 2 < hi && self.text(k) == "," && self.is_word(k + 1) && self.text(k + 2) == "=" {
                name = k + 1;
                first = name;
                continue;
            }
            return Some(if k < hi && self.ends_statement(k) {
                k + 1
            } else {
                k
            });
        }
    }

    /// `case A;` / `case A = 1;` in an enum, starting at `start` with
    /// `case` at `p`.
    fn case(&mut self, start: usize, p: usize, hi: usize) -> Option<usize> {
        let n = p + 1;
        if n + 1 >= hi || !self.is_word(n) {
            return None;
        }
        if !(self.ends_statement(n + 1) || self.text(n + 1) == "=") {
            return None;
        }
        let mut k = n + 1;
        while k < hi {
            match self.text(k) {
                ";" | "?>" | "}" | ")" | "]" => break,
                "(" | "[" | "{" => k = self.close(k, hi).map_or(k + 1, |x| x + 1),
                _ => k += 1,
            }
        }
        self.push(self.text(n), SymbolKind::Constant, "case", start, k - 1);
        Some(if k < hi && self.ends_statement(k) {
            k + 1
        } else {
            k
        })
    }

    /// The position after the `use` statement at `p`: through its `;`, or
    /// the `}` of a trait `use A, B { ... }`.
    fn use_end(&self, p: usize, hi: usize) -> usize {
        let mut k = p + 1;
        while k < hi {
            match self.text(k) {
                ";" | "?>" => return k + 1,
                "}" | ")" | "]" => return k,
                // `use A\{B, C};` is a group; `use A { ... }` ends a trait
                // use.
                "{" => match self.close(k, hi) {
                    Some(x) if self.text(k - 1) == "\\" => k = x + 1,
                    Some(x) => return x + 1,
                    None => k += 1,
                },
                "(" | "[" => k = self.close(k, hi).map_or(k + 1, |x| x + 1),
                _ => k += 1,
            }
        }
        hi
    }

    /// `define('NAME', ...)` at `p`.
    fn define(&mut self, p: usize, hi: usize) -> Option<usize> {
        if p + 3 >= hi || self.text(p + 1) != "(" || self.text(p + 3) != "," {
            return None;
        }
        let close = self.close(p + 1, hi)?;
        let t = self.tok(p + 2);
        if t.class != TokenClass::Literal {
            return None;
        }
        let s = t.text.as_str();
        let name = s
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .or_else(|| s.strip_prefix('"').and_then(|s| s.strip_suffix('"')))?;
        if !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '\\')
        {
            return None;
        }
        self.push(name, SymbolKind::Constant, "define", p, close);
        Some(close + 1)
    }
}

#[cfg(test)]
mod tests;
