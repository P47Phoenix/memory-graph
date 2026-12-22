//! Ruby extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer (default dialect, `//` and `/*`
//! not comments), except the forms [`lex`] finds first: strings with their
//! interpolations, percent literals, regexes, heredocs, symbols, char
//! literals, `@`/`$` variables and comments. Blocks are matched with
//! `graph_core::scan::keyword_close_table` over the block words that open
//! an `end`, after dropping the ones that do not:
//!
//! - `if`/`unless`/`while`/`until` used as modifiers (after a value on the
//!   same line: `x = 1 if y`, `return unless z`, `end while c`);
//! - the `do` of `while`/`until`/`for` on the same line;
//! - an endless `def x = expr` (`=` after the name or parameters, with a
//!   space before it; `def x=(v)` is a setter);
//! - words used as method names or keys (`x.end`, `obj&.class`,
//!   `Foo::class`, `def end`, `if: true`); symbols (`:end`) and strings are
//!   literals already.
//!
//! | Ruby | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `module` | Type | `module` |
//! | `class` | Type | `class` |
//! | `class << self` | Other | `singleton class` |
//! | `def x` in a class, module, singleton class or `Struct.new` block (Function elsewhere: at file level, also in a file-level `describe ... do` block) | Method | `def` |
//! | `def self.x`, `def Foo.x` | Method | `singleton def` |
//! | `NAME = ...` | Constant | `constant` |
//! | `Name = Struct.new(...)` / `Data.define` / `Class.new` / `Module.new` | Type | `Struct.new` / `Data.define` / `Class.new` / `Module.new` |
//! | `attr_reader :a, :b` (each name) | Variable | `attr_reader` / `attr_writer` / `attr_accessor` |
//! | `alias new old`, `alias_method :new, :old` | Method | `alias` / `alias_method` |
//!
//! `class << self` is not a Type, so `--grain class` passes it and returns
//! the enclosing class. `def Foo.bar` carries `Foo` as its owner hint;
//! `def self.x` needs none (it nests in its class). Names are as written:
//! `class Foo::Bar` is `Foo::Bar`, operator methods keep their operator
//! (`==`, `[]=`, `+@`), predicate and setter methods their suffix (`ok?`,
//! `name=`).
//!
//! A class, module or method spans from its keyword through its `end`.
//! Where the stack count and the indentation disagree (a construct the
//! scanner misreads inside), the `end` at the declaration line's column
//! that the indentation points to wins, so one misread word does not move
//! every later declaration. A declaration whose `end` cannot be found
//! spans up to the line before the next one at or left of its column. An
//! endless method, a constant, an `attr_*`, an alias and a `Struct.new`
//! without a block span their statement. Bodies of classes, modules,
//! singleton classes, `Struct.new` blocks and any other block (`do`, `if`,
//! `begin`, ...) are scanned; method bodies are not. Bodies nested more
//! than [`MAX_DEPTH`] deep are not scanned.
//!
//! Known limits: methods defined by metaprogramming (`define_method`) are
//! not symbols; `Foo::BAR = 1` and multiple assignment (`A, B = 1, 2`) are
//! not constants; a heredoc opened inside an interpolation is not lexed.
use graph_core::scan::{close_table, code_index, keyword_close_table, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;

pub struct RubyExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` and `/*` not comments.
pub const RUBY_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "module",
    "class",
    "singleton class",
    "def",
    "singleton def",
    "constant",
    "Struct.new",
    "Data.define",
    "Class.new",
    "Module.new",
    "attr_reader",
    "attr_writer",
    "attr_accessor",
    "alias",
    "alias_method",
];

/// Ruby's reserved words.
const KEYWORDS: &[&str] = &[
    "BEGIN",
    "END",
    "__ENCODING__",
    "__FILE__",
    "__LINE__",
    "alias",
    "and",
    "begin",
    "break",
    "case",
    "class",
    "def",
    "defined",
    "do",
    "else",
    "elsif",
    "end",
    "ensure",
    "false",
    "for",
    "if",
    "in",
    "module",
    "next",
    "nil",
    "not",
    "or",
    "redo",
    "rescue",
    "retry",
    "return",
    "self",
    "super",
    "then",
    "true",
    "undef",
    "unless",
    "until",
    "when",
    "while",
    "yield",
];

/// Words after which a modifier `if` is impossible: an expression is still
/// expected (`x = y or if z ...`).
const START_WORDS: &[&str] = &[
    "and", "or", "not", "if", "unless", "while", "until", "then", "else", "elsif", "do", "begin",
    "case", "when", "in", "rescue", "ensure",
];

/// Nesting depth past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

impl Extractor for RubyExtractor {
    fn language(&self) -> &str {
        "ruby"
    }

    fn extensions(&self) -> &[&str] {
        &["rb", "rake", "gemspec", "ru"]
    }

    fn version(&self) -> String {
        format!("ruby-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors, fused) = lex::tokenize(source);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens, &fused)
        };
        let code = code_index(&tokens, &[TokenClass::Comment]);
        // A name after its sigil (`:end`, `@class`) is no keyword.
        let mut name_like = sigiled(&tokens, &fused);
        for (k, &i) in code.iter().enumerate() {
            name_like[i] |= k > 0 && {
                let p = &tokens[code[k - 1]];
                p.text == "." || p.text == "def"
            } || label(&tokens, &code, k);
        }
        mark_keywords(&mut tokens, KEYWORDS, |_, i| name_like[i]);
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// For every token, whether it is the name (or suffix) of a sigiled name:
/// it starts inside one of `fused`, after its first byte.
fn sigiled(tokens: &[TokenDecl], fused: &[lex::Fused]) -> Vec<bool> {
    let mut f = 0;
    tokens
        .iter()
        .map(|t| {
            let s = t.span.start as usize;
            while f < fused.len() && fused[f].1 <= s {
                f += 1;
            }
            fused.get(f).is_some_and(|r| r.0 < s)
        })
        .collect()
}

/// The code tokens (`code`) with each sigiled name in `fused` merged back
/// into one token of its recorded class (`@x`, `$x`, `:name?`), so the
/// scanner reads them whole; its span covers whole output tokens.
fn fuse(tokens: &[TokenDecl], code: &[usize], fused: &[lex::Fused]) -> Vec<TokenDecl> {
    let mut out = Vec::with_capacity(code.len());
    let mut f = 0;
    let mut k = 0;
    while k < code.len() {
        let t = &tokens[code[k]];
        let s = t.span.start as usize;
        while f < fused.len() && fused[f].0 < s {
            f += 1;
        }
        match fused.get(f) {
            Some(&(a, e, class)) if a == s => {
                let mut j = k + 1;
                let mut text = t.text.clone();
                while j < code.len()
                    && tokens[code[j]].span.end as usize <= e
                    && tokens[code[j - 1]].span.end == tokens[code[j]].span.start
                {
                    text.push_str(&tokens[code[j]].text);
                    j += 1;
                }
                let last = &tokens[code[j - 1]].span;
                out.push(TokenDecl {
                    text,
                    class,
                    span: span_between(&t.span, last),
                });
                f += 1;
                k = j;
            }
            _ => {
                out.push(t.clone());
                k += 1;
            }
        }
    }
    out
}

/// Whether code position `k` is a label key (`if:`, `end: 1`): a `:`
/// right after it, not `::`.
fn label(tokens: &[TokenDecl], code: &[usize], k: usize) -> bool {
    let adj = |a: &TokenDecl, b: &TokenDecl| a.span.end == b.span.start;
    let (Some(&i), Some(&j)) = (code.get(k), code.get(k + 1)) else {
        return false;
    };
    tokens[j].text == ":"
        && adj(&tokens[i], &tokens[j])
        && !code
            .get(k + 2)
            .is_some_and(|&l| tokens[l].text == ":" && adj(&tokens[j], &tokens[l]))
}

/// What a code token is to the block matcher.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bw {
    None,
    /// Opens a block closed by `end`.
    Open,
    /// `end`.
    End,
    /// An endless `def`.
    Endless,
}

/// Symbols in Ruby tokens and sigiled names (as produced by
/// [`lex::tokenize`]).
pub fn symbols(tokens: &[TokenDecl], fused: &[lex::Fused]) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let toks = fuse(tokens, &code, fused);
    let n = toks.len();
    let closes = close_table(&toks);
    let kinds = block_words(&toks, &closes);
    let marks: Vec<TokenDecl> = toks
        .iter()
        .zip(&kinds)
        .map(|(t, k)| TokenDecl {
            text: match k {
                Bw::Open => "<o>",
                Bw::End => "<e>",
                _ => "",
            }
            .to_string(),
            class: TokenClass::Identifier,
            span: t.span,
        })
        .collect();
    let blocks = keyword_close_table(&marks, &[("<o>", "<e>")], false);
    drop(marks);
    let (line_first, next_le) = indentation(&toks);
    let mut s = Scanner {
        stmt_end: stmt_ends(&toks),
        toks: &toks,
        closes,
        kinds,
        blocks,
        line_first,
        next_le,
        out: Vec::new(),
        depth: 0,
    };
    s.body(0, n, Ctx::File);
    s.out
}

fn new_line(toks: &[TokenDecl], c: usize) -> bool {
    c > 0 && toks[c].span.start_line > toks[c - 1].span.end_line
}

fn adjacent(toks: &[TokenDecl], a: usize, b: usize) -> bool {
    toks[a].span.end == toks[b].span.start
}

/// Whether the word at `c` is used as a name, not a keyword: after `.`
/// (`x.end`, `obj&.class`), `::` or `def`, or as a label key (`if:`).
fn name_use(toks: &[TokenDecl], c: usize) -> bool {
    if c > 0 && matches!(toks[c - 1].text.as_str(), "." | "def") {
        return true;
    }
    if c > 1 && toks[c - 1].text == ":" && toks[c - 2].text == ":" && adjacent(toks, c - 2, c - 1) {
        return true;
    }
    c + 1 < toks.len()
        && toks[c + 1].text == ":"
        && adjacent(toks, c, c + 1)
        && !(c + 2 < toks.len() && toks[c + 2].text == ":" && adjacent(toks, c + 1, c + 2))
}

/// Whether the token at `p` ends a value, so an `if` after it on the same
/// line is a modifier.
fn ends_value(toks: &[TokenDecl], p: usize) -> bool {
    let t = &toks[p];
    match t.class {
        TokenClass::Literal => true,
        TokenClass::Identifier | TokenClass::Keyword => !START_WORDS.contains(&t.text.as_str()),
        _ => match t.text.as_str() {
            ")" | "]" | "}" => true,
            // A method suffix: `empty? if x`, `save! unless y`.
            "?" | "!" => {
                p > 0
                    && adjacent(toks, p - 1, p)
                    && matches!(toks[p - 1].class, TokenClass::Identifier)
            }
            _ => false,
        },
    }
}

/// Whether `if`/`unless`/`while`/`until` at `c` is a modifier.
fn modifier(toks: &[TokenDecl], c: usize) -> bool {
    if c == 0 {
        return false;
    }
    let mut p = c - 1;
    if toks[p].text == "\\" && toks[p].span.end_line < toks[c].span.start_line {
        // A continued line: look at what precedes the backslash.
        if p == 0 {
            return false;
        }
        p -= 1;
    } else if new_line(toks, c) {
        return false;
    }
    ends_value(toks, p)
}

/// The last position of a method name starting at `k` (a word with an
/// optional `?`/`!`/`=` suffix, or an operator name), and the name.
fn method_name(toks: &[TokenDecl], k: usize) -> Option<(usize, String)> {
    let t = toks.get(k)?;
    if matches!(t.class, TokenClass::Identifier | TokenClass::Keyword)
        && t.text.starts_with(|c: char| c.is_alphabetic() || c == '_')
    {
        let mut name = t.text.clone();
        let mut e = k;
        if let Some(n) = toks.get(k + 1).filter(|_| adjacent(toks, k, k + 1)) {
            let after = toks.get(k + 2).filter(|_| adjacent(toks, k + 1, k + 2));
            match n.text.as_str() {
                "?" | "!" if !after.is_some_and(|a| a.text == "=") => {
                    name.push_str(&n.text);
                    e = k + 1;
                }
                "=" if !after.is_some_and(|a| matches!(a.text.as_str(), "=" | "~" | ">")) => {
                    name.push('=');
                    e = k + 1;
                }
                _ => {}
            }
        }
        return Some((e, name));
    }
    // An operator: the longest operator name spelled by adjacent tokens.
    let mut text = String::new();
    let mut ends = Vec::new();
    let mut j = k;
    while j < toks.len() && text.len() < 3 {
        if j > k && !adjacent(toks, j - 1, j) {
            break;
        }
        let tt = &toks[j].text;
        if tt.len() != 1 || toks[j].class == TokenClass::Literal || tt == "(" {
            break;
        }
        text.push_str(tt);
        ends.push((j, text.clone()));
        j += 1;
    }
    ends.into_iter()
        .rev()
        .find(|(_, s)| lex::OPERATOR_NAMES.contains(&s.as_str()))
}

/// A `def` header at `c`: the position of its last name token, the name,
/// the singleton prefix (`self` or `Foo` in `def Foo.x`), if any.
fn def_header(toks: &[TokenDecl], c: usize) -> Option<(usize, String, Option<String>)> {
    let mut k = c + 1;
    let mut prefix = None;
    if k + 2 < toks.len()
        && matches!(toks[k].class, TokenClass::Identifier | TokenClass::Keyword)
        && toks[k + 1].text == "."
        && adjacent(toks, k, k + 1)
        && adjacent(toks, k + 1, k + 2)
    {
        prefix = Some(toks[k].text.clone());
        k += 2;
    }
    if k >= toks.len() || toks[k].span.start_line != toks[c].span.end_line {
        return None;
    }
    let (e, name) = method_name(toks, k)?;
    Some((e, name, prefix))
}

/// Whether the `=` at `k` is an assignment (not `==`, `=~`, `=>`, `!=`,
/// `<=`, `>=` or `+=`-style compound).
fn assign_at(toks: &[TokenDecl], k: usize) -> bool {
    toks.get(k).is_some_and(|t| t.text == "=")
        && !(k > 0 && adjacent(toks, k - 1, k) && toks[k - 1].class == TokenClass::Operator)
        && !(k + 1 < toks.len()
            && adjacent(toks, k, k + 1)
            && matches!(toks[k + 1].text.as_str(), "=" | "~" | ">"))
}

/// Whether the `def` at `c` is endless (`def x = 1`, `def x(a) = a`).
fn endless(toks: &[TokenDecl], closes: &[Option<usize>], c: usize) -> bool {
    let Some((e, _, _)) = def_header(toks, c) else {
        return false;
    };
    let line = toks[c].span.start_line;
    let mut k = e + 1;
    if k < toks.len() && toks[k].text == "(" && toks[k].span.start_line == line {
        match closes[k] {
            Some(x) => k = x + 1,
            None => return false,
        }
        return k < toks.len() && assign_at(toks, k) && !new_line(toks, k);
    }
    // Without parameters, the `=` must not touch the name (`def x=(v)` is
    // a setter, taken into the name already).
    k < toks.len() && assign_at(toks, k) && !adjacent(toks, e, k) && !new_line(toks, k)
}

/// Classifies every code token for the block matcher (one linear pass).
fn block_words(toks: &[TokenDecl], closes: &[Option<usize>]) -> Vec<Bw> {
    let n = toks.len();
    let mut out = vec![Bw::None; n];
    let mut depth = 0usize;
    // Bracket depth of a `while`/`until`/`for` whose `do` may follow on its
    // line.
    let mut loop_pending: Option<usize> = None;
    for c in 0..n {
        let t = &toks[c];
        if let Some(d) = loop_pending {
            if (new_line(toks, c) && depth <= d) || (t.text == ";" && depth == d) {
                loop_pending = None;
            }
        }
        if t.class != TokenClass::Identifier {
            if t.class != TokenClass::Literal {
                match t.text.as_str() {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            continue;
        }
        let word = t.text.as_str();
        if !matches!(
            word,
            "end"
                | "class"
                | "module"
                | "def"
                | "case"
                | "begin"
                | "if"
                | "unless"
                | "while"
                | "until"
                | "for"
                | "do"
        ) || name_use(toks, c)
        {
            continue;
        }
        out[c] = match word {
            "end" => Bw::End,
            "class" | "module" | "case" | "begin" => Bw::Open,
            "def" if endless(toks, closes, c) => Bw::Endless,
            "def" => Bw::Open,
            "if" | "unless" if modifier(toks, c) => Bw::None,
            "if" | "unless" => Bw::Open,
            "while" | "until" if modifier(toks, c) => Bw::None,
            "while" | "until" | "for" => {
                loop_pending = Some(depth);
                Bw::Open
            }
            "do" if loop_pending == Some(depth) => {
                loop_pending = None;
                Bw::None
            }
            _ => Bw::Open,
        };
    }
    out
}

/// Whether the line break before `j` continues the statement: after a
/// `\`, `,`, `.` or an operator, or before a leading `.` / `&.`.
fn continued(toks: &[TokenDecl], j: usize) -> bool {
    let p = &toks[j - 1];
    if p.text == "|" && block_params_end(toks, j - 1) {
        return false;
    }
    if p.class == TokenClass::Operator || matches!(p.text.as_str(), "\\" | "," | ".") {
        return true;
    }
    let t = &toks[j];
    t.text == "." || (t.text == "&" && toks.get(j + 1).is_some_and(|n| n.text == "."))
}

/// Whether the `|` at `e` closes block parameters (`do |x|`, `{ |a, b|`):
/// an earlier `|` on its line follows `do` or `{`. Looks back over that
/// line only (each line once, from its last token).
fn block_params_end(toks: &[TokenDecl], e: usize) -> bool {
    let line = toks[e].span.start_line;
    let mut k = e;
    while k > 0 && toks[k - 1].span.end_line == line {
        k -= 1;
        if toks[k].text == "|" {
            return k > 0 && matches!(toks[k - 1].text.as_str(), "do" | "{");
        }
    }
    false
}

/// For every code position, the last position of the statement it starts:
/// up to (not including) the first later `;` or unbroken line start at its
/// bracket depth, or the closer of the bracket around it.
fn stmt_ends(toks: &[TokenDecl]) -> Vec<usize> {
    let n = toks.len();
    let mut out: Vec<usize> = (0..n).collect();
    let mut pending: Vec<Vec<usize>> = vec![Vec::new()];
    for j in 0..n {
        let t = &toks[j];
        let code = t.class != TokenClass::Literal;
        let closer = code && matches!(t.text.as_str(), ")" | "]" | "}");
        let brk = (new_line(toks, j) && !continued(toks, j)) || (code && t.text == ";");
        if closer {
            for p in pending.last_mut().map(std::mem::take).unwrap_or_default() {
                out[p] = j - 1;
            }
            if pending.len() > 1 {
                pending.pop();
            }
        } else if brk {
            for p in pending.last_mut().map(std::mem::take).unwrap_or_default() {
                out[p] = j - 1;
            }
        }
        if let Some(level) = pending.last_mut() {
            level.push(j);
        }
        if code && matches!(t.text.as_str(), "(" | "[" | "{") {
            pending.push(Vec::new());
        }
    }
    for level in pending {
        for p in level {
            out[p] = n - 1;
        }
    }
    out
}

/// For every code position, the line-start token of its line (the first
/// token on the line, when that is not a literal), and for every
/// line-start token the next one at or left of its column.
fn indentation(toks: &[TokenDecl]) -> (Vec<Option<usize>>, Vec<Option<usize>>) {
    let n = toks.len();
    let mut line_first = vec![None; n];
    let mut next_le = vec![None; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut cur = None;
    for j in 0..n {
        let starts = j == 0 || new_line(toks, j);
        if starts {
            cur = (toks[j].class != TokenClass::Literal).then_some(j);
            if let Some(l) = cur {
                let col = toks[l].span.start_col;
                while let Some(&top) = stack.last() {
                    if toks[top].span.start_col >= col {
                        next_le[top] = Some(l);
                        stack.pop();
                    } else {
                        break;
                    }
                }
                stack.push(l);
            }
        }
        line_first[j] = cur;
    }
    (line_first, next_le)
}

/// What encloses a body.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    File,
    /// A class, module or `Struct.new` block.
    Class,
    /// `class << self`.
    Singleton,
}

struct Scanner<'a> {
    /// Code tokens (comments dropped).
    toks: &'a [TokenDecl],
    /// [`close_table`] of `toks`.
    closes: Vec<Option<usize>>,
    kinds: Vec<Bw>,
    /// Matching `end` of each opener.
    blocks: Vec<Option<usize>>,
    stmt_end: Vec<usize>,
    line_first: Vec<Option<usize>>,
    next_le: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    depth: usize,
}

impl Scanner<'_> {
    fn text(&self, c: usize) -> &str {
        &self.toks[c].text
    }

    fn col(&self, c: usize) -> u32 {
        self.toks[c].span.start_col
    }

    fn same_line(&self, a: usize, b: usize) -> bool {
        self.toks[a].span.start_line == self.toks[b].span.start_line
    }

    fn push(
        &mut self,
        name: String,
        kind: SymbolKind,
        lang: &str,
        first: usize,
        last: usize,
        owner: Option<String>,
    ) {
        self.out.push(SymbolDecl {
            name,
            kind,
            lang_kind: Some(lang.to_string()),
            span: span_between(&self.toks[first].span, &self.toks[last].span),
            owner,
        });
    }

    /// Statement end of `c`, capped below `hi`.
    fn stmt(&self, c: usize, hi: usize) -> usize {
        self.stmt_end[c].clamp(c, hi - 1)
    }

    /// The `end` of the class, module or `def` opened at `c`, within
    /// `[c, hi)`: the matching `end`, unless the indentation points to an
    /// `end` at the declaration line's column that the count disagrees
    /// with; without either, the line before the next one at or left of
    /// that column (or the header statement).
    fn decl_end(&self, c: usize, hi: usize) -> usize {
        let m = self.blocks[c].filter(|&m| m < hi);
        let ls = self.line_first[c];
        let at_col = |j: usize| {
            ls.is_some_and(|l| self.line_first[j] == Some(j) && self.col(j) == self.col(l))
        };
        if let Some(m) = m {
            if self.same_line(c, m) || at_col(m) {
                return m;
            }
        }
        let dedent = ls.and_then(|l| self.next_le[l]).filter(|&j| j < hi);
        if let Some(j) = dedent.filter(|&j| self.kinds[j] == Bw::End && at_col(j)) {
            return j;
        }
        if let Some(m) = m {
            return m;
        }
        match dedent {
            Some(j) if j > c + 1 => j - 1,
            _ => self.stmt(c, hi),
        }
    }

    fn body(&mut self, lo: usize, hi: usize, ctx: Ctx) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, ctx);
        self.depth -= 1;
    }

    fn stmt_start(&self, c: usize, lo: usize) -> bool {
        c == lo
            || new_line(self.toks, c)
            || matches!(
                self.text(c - 1),
                ";" | "{" | "then" | "else" | "do" | "begin"
            )
    }

    /// Declarations in code positions `[lo, hi)`.
    fn body_inner(&mut self, lo: usize, hi: usize, ctx: Ctx) {
        let mut c = lo;
        while c < hi {
            match self.kinds[c] {
                Bw::Open if matches!(self.text(c), "class" | "module" | "def") => {
                    c = self.declaration(c, hi, ctx) + 1;
                    continue;
                }
                Bw::Endless => {
                    let end = self.stmt(c, hi);
                    let end = self.through_blocks(c, end, hi);
                    self.def(c, end, ctx);
                    c = end + 1;
                    continue;
                }
                _ => {}
            }
            if self.stmt_start(c, lo) {
                if let Some(next) = self.statement(c, hi, ctx) {
                    c = next;
                    continue;
                }
            }
            c += 1;
        }
    }

    /// A class, module or method opened at `c`; returns its last position.
    fn declaration(&mut self, c: usize, hi: usize, ctx: Ctx) -> usize {
        let end = self.decl_end(c, hi);
        match self.text(c) {
            "def" => {
                self.def(c, end, ctx);
                end
            }
            kw => {
                let class = kw == "class";
                // `class << obj`.
                if class
                    && c + 3 <= end
                    && self.text(c + 1) == "<"
                    && self.text(c + 2) == "<"
                    && adjacent(self.toks, c + 1, c + 2)
                {
                    // Named by its object when that is a name (`self`, `obj`,
                    // `@x`, `Foo`); any other expression gives no symbol.
                    let t = &self.toks[c + 3];
                    let named = (t.class == TokenClass::Identifier
                        && t.text
                            .trim_start_matches(['@', '$'])
                            .starts_with(|ch: char| ch.is_alphabetic() || ch == '_'))
                        || (t.class == TokenClass::Keyword && t.text == "self");
                    if named {
                        let name = t.text.clone();
                        self.push(name, SymbolKind::Other, "singleton class", c, end, None);
                    }
                    self.body(c + 4, end, Ctx::Singleton);
                    return end;
                }
                let Some((name, last)) = self.const_path(c + 1, end) else {
                    return end;
                };
                let lang = if class { "class" } else { "module" };
                self.push(name, SymbolKind::Type, lang, c, end, None);
                self.body(last + 1, end, Ctx::Class);
                end
            }
        }
    }

    /// `Foo`, `Foo::Bar`, `::Foo` from `k` (not past `end`): the name as
    /// written (without a leading `::`) and its last position.
    fn const_path(&self, k: usize, end: usize) -> Option<(String, usize)> {
        let mut k = k;
        let mut name = String::new();
        let mut last = None;
        let colons = |j: usize| {
            j < end
                && self.text(j) == ":"
                && self.text(j + 1) == ":"
                && adjacent(self.toks, j, j + 1)
        };
        if k <= end && colons(k) && self.toks[k].span.start_line == self.toks[k - 1].span.end_line {
            k += 2;
        }
        while k <= end
            && matches!(self.toks[k].class, TokenClass::Identifier)
            && self.toks[k]
                .text
                .starts_with(|c: char| c.is_alphabetic() || c == '_')
            && self.toks[k].span.start_line == self.toks[k - 1].span.end_line
        {
            name.push_str(self.text(k));
            last = Some(k);
            if colons(k + 1) && adjacent(self.toks, k, k + 1) && k + 3 <= end {
                name.push_str("::");
                k += 3;
                continue;
            }
            break;
        }
        Some((name, last?))
    }

    /// A method `def` at `c` running through `end`.
    fn def(&mut self, c: usize, end: usize, ctx: Ctx) {
        let Some((_, name, prefix)) = def_header(self.toks, c) else {
            return;
        };
        let (kind, lang, owner) = match prefix {
            Some(p) => {
                let owner = (p != "self").then_some(p);
                (SymbolKind::Method, "singleton def", owner)
            }
            None if ctx == Ctx::File => (SymbolKind::Function, "def", None),
            None => (SymbolKind::Method, "def", None),
        };
        self.push(name, kind, lang, c, end, owner);
    }

    /// A constant, `Struct.new` assignment, `attr_*` or alias statement at
    /// `c`; returns where to go on.
    fn statement(&mut self, c: usize, hi: usize, ctx: Ctx) -> Option<usize> {
        let t = &self.toks[c];
        if t.class != TokenClass::Identifier {
            return None;
        }
        let word = t.text.clone();
        let end = self.stmt(c, hi);
        match word.as_str() {
            "attr_reader" | "attr_writer" | "attr_accessor" => {
                for k in c + 1..=end {
                    let tk = &self.toks[k];
                    if tk.class == TokenClass::Literal {
                        if let Some(name) = literal_name(&tk.text) {
                            self.push(name, SymbolKind::Variable, &word, k, k, None);
                        }
                    }
                }
                return Some(end + 1);
            }
            "alias" | "alias_method" => {
                let k = (c + 1..=end).find(|&k| self.text(k) != "(")?;
                let tk = &self.toks[k];
                let name = if tk.class == TokenClass::Literal {
                    literal_name(&tk.text)?
                } else if word == "alias" {
                    method_name(self.toks, k)?.1
                } else {
                    return None;
                };
                // An alias is one line (`alias eql? ==` ends in an operator
                // that is no continuation).
                let line = self.toks[c].span.start_line;
                let end = (c..=end)
                    .take_while(|&j| self.toks[j].span.start_line == line)
                    .last()
                    .unwrap_or(c);
                self.push(name, SymbolKind::Method, &word, c, end, None);
                return Some(end + 1);
            }
            _ => {}
        }
        // `NAME = ...`, `Name = Struct.new(...) do ... end`.
        if !word.starts_with(|ch: char| ch.is_ascii_uppercase()) || c + 1 >= hi {
            return None;
        }
        // `X = ...`, or `X ||= ...`.
        let or_assign = c + 3 < hi
            && self.text(c + 1) == "|"
            && self.text(c + 2) == "|"
            && self.text(c + 3) == "="
            && adjacent(self.toks, c + 1, c + 2)
            && adjacent(self.toks, c + 2, c + 3);
        if !assign_at(self.toks, c + 1) && !or_assign {
            return None;
        }
        let v = if or_assign { c + 4 } else { c + 2 };
        if v + 2 < hi && self.text(v + 1) == "." {
            let lang = match (self.text(v), self.text(v + 2)) {
                ("Struct", "new") => Some("Struct.new"),
                ("Data", "define") => Some("Data.define"),
                ("Class", "new") => Some("Class.new"),
                ("Module", "new") => Some("Module.new"),
                _ => None,
            };
            if let Some(lang) = lang {
                let mut k = v + 3;
                if k < hi && self.text(k) == "(" && adjacent(self.toks, v + 2, k) {
                    k = self.closes[k].filter(|&x| x < hi).map_or(k, |x| x + 1);
                }
                let (last, body) = match k {
                    _ if k < hi && self.kinds[k] == Bw::Open && self.text(k) == "do" => {
                        let e = self.blocks[k].filter(|&e| e < hi).unwrap_or(end);
                        (e, Some((k + 1, e)))
                    }
                    _ if k < hi && self.text(k) == "{" => {
                        let e = self.closes[k].filter(|&e| e < hi).unwrap_or(end);
                        (e, Some((k + 1, e)))
                    }
                    _ => (end, None),
                };
                let last = last.max(c);
                self.push(word, SymbolKind::Type, lang, c, last, None);
                if let Some((lo, e)) = body {
                    self.body(lo, e.max(lo), Ctx::Class);
                }
                return Some(last + 1);
            }
        }
        // The span runs through a block in the value; what the block holds
        // is still scanned, within it (`Test = proc do def x ... end end`).
        let last = self.through_blocks(c, end, hi);
        self.push(word, SymbolKind::Constant, "constant", c, last, None);
        if last > end {
            self.body(end + 1, last, ctx);
        }
        Some(last + 1)
    }

    /// `end` (a statement's last position) moved past the `end` of any
    /// block opened in the statement and closed after it (`C = lambda do
    /// ... end`, `def d = begin ... end`), not to `hi` or beyond.
    fn through_blocks(&self, c: usize, mut end: usize, hi: usize) -> usize {
        let mut k = c + 1;
        while k <= end {
            if self.kinds[k] == Bw::Open {
                if let Some(e) = self.blocks[k].filter(|&e| e > end && e < hi) {
                    end = e;
                }
            }
            k += 1;
        }
        end
    }
}

/// The name a symbol or string literal stands for: `:a` / `"a"` / `'a'`
/// is `a`; `None` for anything else or an empty name.
fn literal_name(t: &str) -> Option<String> {
    let s = t.strip_prefix(':').unwrap_or(t);
    let s = s
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(s);
    let ok = !s.is_empty()
        && s.trim() == s
        && !s.contains(['#', '"', '\'', '\n', '\r', ' '])
        && (t.starts_with(':') || t.starts_with(['"', '\'']));
    ok.then(|| s.to_string())
}

#[cfg(test)]
mod tests;
