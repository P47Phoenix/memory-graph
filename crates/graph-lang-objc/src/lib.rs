//! Objective-C and Objective-C++ extractor: a token-stream scanner, not a
//! parser.
//!
//! Tokens come from the shared tokenizer's default dialect, except the
//! forms [`lex`] finds first (strings, character literals, raw strings,
//! comments). `@interface`, `@implementation` and `@protocol` blocks run to
//! their `@end`; the C and C++ declarations outside and inside them are
//! found with the rules of the C extractor ([`c`]).
//!
//! | Objective-C | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `@interface Box : NSObject` | Type | `interface` |
//! | `@interface Box (Drawing)` (named `Box(Drawing)`) | Type | `category` |
//! | `@interface Box ()` (named `Box`) | Type | `extension` |
//! | `@protocol P` with a body | Type | `protocol` |
//! | `@implementation Box`, `@implementation Box (Drawing)` | Type | `implementation` |
//! | `- (id)initWithFrame:(CGRect)f style:(int)s` (named `initWithFrame:style:`) | Method | `method` |
//! | `+ (id)sharedBox` | Method | `class_method` |
//! | `@property (nonatomic) int size, *other;` | Variable | `property` |
//! | `#define` | Other | `macro` |
//! | `struct` `union` `enum` (and C++ `class`) with a body | Type | the keyword |
//! | `NS_ENUM`, `NS_OPTIONS`, `CF_ENUM`, ... | Type | `enum` |
//! | an enumerator | Constant | `enumerator` |
//! | `typedef`, C++ `using X = ...;` | Type | `typedef` / `using` |
//! | a function definition | Function | `function` (`operator`) |
//! | a global variable / constant | Variable / Constant | `variable` / `const` |
//! | C++ `namespace` | Module | `namespace` |
//! | C++ member functions | Method | `method` `constructor` `destructor` `operator` |
//! | C++ data members | Variable / Constant | `field` / `const` |
//!
//! A method is named by its whole selector, a colon after each part that
//! takes an argument; its parts stay identifier tokens. A method nests in
//! its `@interface` or `@implementation`, so it needs no owner hint; a C++
//! member defined out of its class (`int Box::area() { ... }`) has one. A
//! declaration in an `@interface` or `@protocol` spans through its `;`, a
//! definition through the `}` of its body. Bodies are not scanned.
//!
//! `.m` and `.mm` belong to other languages too. A file that does not read
//! as Objective-C ([`sniff`]) keeps exactly the tokens of the fallback
//! tokenizer and has no symbols; its language is `objc` all the same.
//!
//! Conditional code: all branches of an `#if` are scanned when each closes
//! the brackets and blocks it opens, else the first one; an `#if 0` branch
//! is not (its `#define`s are).
//!
//! Only an unterminated `/*` sets `has_errors`, and the file then gets
//! tokens only.
//!
//! Known limits: instance variables are not symbols, nor are `@class` and
//! `@protocol P;` forward declarations and C prototypes; a method declared
//! by a macro (`RCT_EXPORT_METHOD(...)`) is not one; a file whose first
//! line could be of another language and that has no directive, no `@` word
//! and no C function up front is taken for that language, as is one that
//! starts with a directive with a space after its `#` that could be a
//! sentence (`# define the_name 1`, `# if x`); those of the C
//! extractor (only the first declarator of `int a, b;`, for one).
use graph_core::scan::{mark_keywords, span_between};
use graph_core::tokenizer::{self, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod c;
pub mod lex;
mod sniff;

use c::{Level, Scanner};

pub struct ObjcExtractor;

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "interface",
    "category",
    "extension",
    "protocol",
    "implementation",
    "method",
    "class_method",
    "property",
    "macro",
    "struct",
    "union",
    "enum",
    "class",
    "enumerator",
    "typedef",
    "using",
    "namespace",
    "function",
    "operator",
    "constructor",
    "destructor",
    "variable",
    "const",
    "field",
];

/// Words that are keywords after an `@`.
const AT_KEYWORDS: &[&str] = &[
    "autoreleasepool",
    "available",
    "catch",
    "class",
    "compatibility_alias",
    "defs",
    "dynamic",
    "encode",
    "end",
    "finally",
    "implementation",
    "import",
    "interface",
    "optional",
    "package",
    "private",
    "property",
    "protected",
    "protocol",
    "public",
    "required",
    "selector",
    "synchronized",
    "synthesize",
    "throw",
    "try",
];

/// Qualifiers that can stand between a type and the name it declares.
const QUALIFIERS: &[&str] = &[
    "const",
    "volatile",
    "nullable",
    "nonnull",
    "null_unspecified",
    "_Nullable",
    "_Nonnull",
    "_Null_unspecified",
    "__nullable",
    "__nonnull",
    "__null_unspecified",
    "__weak",
    "__strong",
    "__unsafe_unretained",
    "__autoreleasing",
    "__block",
    "__kindof",
    "__unused",
    "restrict",
    "__restrict",
];

impl Extractor for ObjcExtractor {
    fn language(&self) -> &str {
        "objc"
    }

    fn extensions(&self) -> &[&str] {
        &["m", "mm"]
    }

    fn version(&self) -> String {
        format!("objc-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        if !sniff::is_objc(source, &tokens) {
            return Extraction {
                symbols: Vec::new(),
                tokens: tokenizer::tokenize(source),
                has_errors: false,
            };
        }
        let (code, macros) = preprocess(&tokens);
        let cpp = looks_like_cpp(&tokens, &code);
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(&tokens, &code, macros, cpp)
        };
        let words = if cpp { c::CPP_KEYWORDS } else { c::C_KEYWORDS };
        // Directive names (`#if`) stay identifiers, as in C.
        mark_keywords(&mut tokens, words, |t, i| {
            t[..i]
                .iter()
                .rev()
                .find(|t| t.class != TokenClass::Comment)
                .is_some_and(|p| p.text == "#")
        });
        mark_keywords(&mut tokens, AT_KEYWORDS, |t, i| {
            !(i > 0 && t[i - 1].text == "@" && t[i - 1].span.end == t[i].span.start)
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

fn symbols(
    tokens: &[TokenDecl],
    code: &[usize],
    macros: Vec<SymbolDecl>,
    cpp: bool,
) -> Vec<SymbolDecl> {
    let marks = Marks::new(tokens, code);
    let mut s = ObjcScanner {
        c: Scanner {
            tokens,
            code,
            pairs: &marks.pairs,
            out: macros,
            cpp,
            depth: 0,
            memo: c::Memo::default(),
        },
        marks: &marks,
    };
    s.run();
    let mut symbols = s.c.out;
    symbols.sort_by_key(|s| (s.span.start, std::cmp::Reverse(s.span.end)));
    symbols
}

/// Whether code tokens use C++-only syntax: `class Name {`/`:`,
/// `namespace Name {`, `template <`, an access specifier `public:`, or a
/// qualified name `A::b`.
fn looks_like_cpp(tokens: &[TokenDecl], code: &[usize]) -> bool {
    let text = |k: usize| code.get(k).map_or("", |&i| tokens[i].text.as_str());
    let ident = |k: usize| {
        code.get(k)
            .is_some_and(|&i| tokens[i].class == TokenClass::Identifier)
    };
    let adjacent = |k: usize| match (code.get(k), code.get(k + 1)) {
        (Some(&a), Some(&b)) => tokens[a].span.end == tokens[b].span.start,
        _ => false,
    };
    (0..code.len()).any(|k| match text(k) {
        "@" => false,
        "class" | "namespace" => {
            (k == 0 || text(k - 1) != "@") && ident(k + 1) && matches!(text(k + 2), "{" | ":")
        }
        "template" => text(k + 1) == "<",
        "public" | "private" | "protected" => {
            (k == 0 || text(k - 1) != "@") && text(k + 1) == ":" && text(k + 2) != ":"
        }
        // Not the selector `a::b`: that has no name before a `(` or `<`,
        // and a call of it is in brackets.
        ":" => {
            k > 0
                && ident(k - 1)
                && text(k + 1) == ":"
                && ident(k + 2)
                && adjacent(k - 1)
                && adjacent(k)
                && adjacent(k + 1)
                && !matches!(text(k + 3), ")" | ":")
        }
        _ => false,
    })
}

/// An open `#if` group.
struct Group {
    /// Whether the current branch is an `#if 0`.
    dead: bool,
    /// Where the first compiled branch ends in the code, once it has, and
    /// its balance: opened less closed, and the least on the way.
    first: Option<(usize, i32, i32)>,
    /// Compiled branches so far, and whether one is not balanced.
    branches: usize,
    unbalanced: bool,
    /// The balance of the current branch.
    now: i32,
    least: i32,
}

impl Group {
    fn new(dead: bool) -> Self {
        Self {
            dead,
            first: None,
            branches: 0,
            unbalanced: false,
            now: 0,
            least: 0,
        }
    }

    fn count(&mut self, delta: i32) {
        self.now += delta;
        self.least = self.least.min(self.now);
    }

    /// Ends the current branch, `len` code tokens in.
    fn end_branch(&mut self, len: usize) {
        if !self.dead {
            self.branches += 1;
            self.unbalanced |= self.now != 0 || self.least < 0;
            self.first.get_or_insert((len, self.now, self.least));
        }
        (self.dead, self.now, self.least) = (false, 0, 0);
    }
}

/// Code token indices (no comments, no directives, of each `#if` group all
/// branches if each is balanced, else the first) and the `#define`s of
/// every branch.
fn preprocess(tokens: &[TokenDecl]) -> (Vec<usize>, Vec<SymbolDecl>) {
    let mut code: Vec<usize> = Vec::with_capacity(tokens.len());
    let mut macros = Vec::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut dead = 0usize;
    let close = |groups: &mut Vec<Group>, code: &mut Vec<usize>, dead: &mut usize| {
        let Some(mut g) = groups.pop() else {
            return;
        };
        *dead -= usize::from(g.dead);
        g.end_branch(code.len());
        let Some((end, now, least)) = g.first else {
            return;
        };
        if g.branches > 1 && !g.unbalanced {
            return;
        }
        // Later branches are left out.
        code.truncate(end);
        if let Some(outer) = groups.last_mut() {
            outer.least = outer.least.min(outer.now + least);
            outer.count(now);
        }
    };
    let mut line = 0;
    let mut i = 0;
    while let Some(t) = tokens.get(i) {
        if t.class == TokenClass::Comment {
            i += 1;
            continue;
        }
        let first_on_line = t.span.start_line > line;
        line = t.span.end_line;
        if t.text != "#" || !first_on_line {
            if dead == 0 {
                if let Some(g) = groups.last_mut() {
                    g.count(balance(tokens, i));
                }
                code.push(i);
            }
            i += 1;
            continue;
        }
        // A directive runs to the end of its line, continued by a `\`.
        let mut j = i;
        while let Some(next) = tokens.get(j + 1) {
            line = tokens[j].span.end_line + u32::from(tokens[j].text == "\\");
            if next.span.start_line > line {
                break;
            }
            j += 1;
        }
        line = tokens[j].span.end_line;
        let words: Vec<usize> = (i + 1..=j)
            .filter(|&k| tokens[k].class != TokenClass::Comment)
            .collect();
        match words.first().map(|&d| tokens[d].text.as_str()) {
            Some(w @ ("if" | "ifdef" | "ifndef")) => {
                let never = w == "if" && words.len() == 2 && tokens[words[1]].text == "0";
                dead += usize::from(never);
                groups.push(Group::new(never));
            }
            Some("elif" | "else" | "elifdef" | "elifndef") => {
                if let Some(g) = groups.last_mut() {
                    dead -= usize::from(g.dead);
                    g.end_branch(code.len());
                }
            }
            Some("endif") => close(&mut groups, &mut code, &mut dead),
            _ => {}
        }
        if let [d, n, ..] = words[..] {
            if tokens[d].text == "define" && tokens[n].class == TokenClass::Identifier {
                let last = *words.last().unwrap_or(&n);
                macros.push(SymbolDecl::new(
                    tokens[n].text.clone(),
                    SymbolKind::Other,
                    Some("macro".into()),
                    span_between(&t.span, &tokens[last].span),
                ));
            }
        }
        i = j + 1;
    }
    while !groups.is_empty() {
        close(&mut groups, &mut code, &mut dead);
    }
    (code, macros)
}

/// 1 for a token that opens a bracket or an Objective-C block, -1 for one
/// that closes it, else 0.
fn balance(tokens: &[TokenDecl], i: usize) -> i32 {
    let t = &tokens[i];
    if t.class == TokenClass::Literal {
        return 0;
    }
    match t.text.as_str() {
        "(" | "[" | "{" => 1,
        ")" | "]" | "}" => -1,
        "@" => match tokens.get(i + 1).map(|n| n.text.as_str()) {
            Some("interface" | "implementation") => 1,
            Some("protocol") if !matches!(protocol_end(tokens, i), ";" | "," | "") => 1,
            Some("end") => -1,
            _ => 0,
        },
        _ => 0,
    }
}

/// The token after the name of the `@protocol` at `i`: `;` or `,` for a
/// forward declaration, empty for the expression `@protocol(P)`.
fn protocol_end(tokens: &[TokenDecl], i: usize) -> &str {
    match (tokens.get(i + 2), tokens.get(i + 3)) {
        (Some(name), Some(after)) if name.class == TokenClass::Identifier => &after.text,
        _ => "",
    }
}

/// What an `@` word at a code position bounds.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    No,
    /// `@interface`, `@implementation` or `@protocol P` with a body.
    Open,
    /// `@end`.
    End,
}

/// Tables over the code tokens, built in linear passes.
struct Marks {
    marks: Vec<Mark>,
    /// The first position with a mark at or after each one.
    next_mark: Vec<usize>,
    /// The first method in column 1 at or after each position: it cannot
    /// be inside a body, however the braces before it read.
    next_method: Vec<usize>,
    /// The closer of each bracket, each kind matched on its own; a brace
    /// left open does not reach past a mark or a method in column 1.
    pairs: Vec<Option<usize>>,
}

impl Marks {
    fn new(tokens: &[TokenDecl], code: &[usize]) -> Self {
        let n = code.len();
        let tok = |c: usize| code.get(c).map(|&i| &tokens[i]);
        let text = |c: usize| tok(c).map_or("", |t| t.text.as_str());
        let ident = |c: usize| tok(c).is_some_and(|t| t.class == TokenClass::Identifier);
        let marks: Vec<Mark> = (0..n)
            .map(|c| {
                let adjacent = match (tok(c), tok(c + 1)) {
                    (Some(a), Some(b)) => a.span.end == b.span.start,
                    _ => false,
                };
                if text(c) != "@" || !adjacent {
                    return Mark::No;
                }
                match text(c + 1) {
                    "interface" | "implementation" if ident(c + 2) => Mark::Open,
                    "protocol" if ident(c + 2) && !matches!(text(c + 3), ";" | "," | "") => {
                        Mark::Open
                    }
                    "end" => Mark::End,
                    _ => Mark::No,
                }
            })
            .collect();
        let mut pairs = vec![None; n];
        let mut open: [Vec<usize>; 3] = Default::default();
        let mut methods = vec![false; n];
        for c in 0..n {
            let t = text(c);
            if tok(c).is_some_and(|t| t.class == TokenClass::Literal) {
                continue;
            }
            if matches!(t, "-" | "+") && tok(c).is_some_and(|t| t.span.start_col == 1) {
                // `- (type)name` and a `:`, `{` or `;`, or a line break.
                let type_end = (c + 2..n.min(c + 40)).find(|&k| matches!(text(k), "{" | ";" | ")"));
                methods[c] = text(c + 1) == "("
                    && type_end.is_some_and(|k| {
                        text(k) == ")"
                            && ident(k + 1)
                            && (matches!(text(k + 2), ":" | "{" | ";") || k + 2 >= n)
                    });
            }
            if marks[c] != Mark::No || methods[c] {
                open.iter_mut().for_each(Vec::clear);
            }
            match t {
                "(" => open[0].push(c),
                "[" => open[1].push(c),
                "{" => open[2].push(c),
                ")" | "]" | "}" => {
                    let kind = match t {
                        ")" => 0,
                        "]" => 1,
                        _ => 2,
                    };
                    if let Some(o) = open[kind].pop() {
                        pairs[o] = Some(c);
                    }
                }
                _ => {}
            }
        }
        let next = |hit: &dyn Fn(usize) -> bool| {
            let mut out = vec![n; n + 1];
            for c in (0..n).rev() {
                out[c] = if hit(c) { c } else { out[c + 1] };
            }
            out
        };
        Self {
            next_mark: next(&|c| marks[c] != Mark::No),
            next_method: next(&|c| methods[c]),
            marks,
            pairs,
        }
    }
}

/// The `@` words that stand between declarations (`@protocol`,
/// also an expression, is told apart by the name after it).
const MEMBER_WORDS: &[&str] = &[
    "property",
    "synthesize",
    "dynamic",
    "class",
    "import",
    "optional",
    "required",
    "public",
    "private",
    "protected",
    "package",
    "compatibility_alias",
];

struct ObjcScanner<'a> {
    c: Scanner<'a>,
    marks: &'a Marks,
}

impl ObjcScanner<'_> {
    fn text(&self, c: usize) -> &str {
        if c < self.c.code.len() {
            self.c.text(c)
        } else {
            ""
        }
    }

    fn is_ident(&self, c: usize) -> bool {
        c < self.c.code.len() && self.c.is_ident(c)
    }

    /// The closer of the bracket `b` at `c`, if before `hi`.
    fn group(&self, c: usize, b: &str, hi: usize) -> Option<usize> {
        if c >= hi || self.text(c) != b || self.c.tok(c).class == TokenClass::Literal {
            return None;
        }
        self.c.close_of(c).filter(|&x| x < hi)
    }

    /// The closer of any bracket at `c`, if before `hi`.
    fn any_group(&self, c: usize, hi: usize) -> Option<usize> {
        self.c.close_of(c).filter(|&x| x < hi)
    }

    /// Whether the `@` word `w` is at `c`.
    fn at(&self, c: usize, w: &str) -> bool {
        self.text(c) == "@"
            && self.text(c + 1) == w
            && self.c.tok(c).span.end == self.c.tok(c + 1).span.start
    }

    fn c_code(&mut self, lo: usize, hi: usize) {
        if lo < hi {
            self.c.body(lo, hi, &Level::File);
        }
    }

    fn run(&mut self) {
        let n = self.c.code.len();
        let mut c = 0;
        while c < n {
            let mark = self.marks.next_mark[c];
            self.members(c, mark, false, false);
            if mark >= n {
                return;
            }
            c = match self.marks.marks[mark] {
                Mark::Open => self.block(mark),
                _ => mark + 2,
            };
        }
    }

    /// The `>` closing the `<` at `c`, close by.
    fn angles(&self, c: usize, hi: usize) -> Option<usize> {
        let mut depth = 0usize;
        for k in c..hi.min(c + 256) {
            match self.text(k) {
                "<" => depth += 1,
                ">" => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                ";" | "{" | "}" => return None,
                _ => {}
            }
        }
        None
    }

    /// The `@interface`, `@implementation` or `@protocol` at `c`; returns
    /// where to go on.
    fn block(&mut self, c: usize) -> usize {
        let word = self.text(c + 1).to_string();
        let mut name = self.text(c + 2).to_string();
        let mut lang = word.as_str();
        // Up to its `@end`, or to the next block when that is missing.
        let end = self.marks.next_mark[c + 1];
        let closed = end < self.c.code.len() && self.marks.marks[end] == Mark::End;
        let (last, next) = if closed {
            (end + 1, end + 2)
        } else {
            (end - 1, end)
        };
        let mut p = c + 3;
        if let Some(close) = (self.text(p) == "<").then(|| self.angles(p, end)).flatten() {
            p = close + 1;
        }
        if let Some(close) = self.group(p, "(", end) {
            let category: String = (p + 1..close).map(|k| self.text(k)).collect();
            if !category.is_empty() {
                name = format!("{name}({category})");
            }
            if word == "interface" {
                lang = if category.is_empty() {
                    "extension"
                } else {
                    "category"
                };
            }
            p = close + 1;
        }
        if self.text(p) == ":" && self.is_ident(p + 1) {
            p += 2;
        }
        while let Some(close) = (self.text(p) == "<").then(|| self.angles(p, end)).flatten() {
            p = close + 1;
        }
        // Instance variables.
        if let Some(close) = self.group(p, "{", end) {
            p = close + 1;
        }
        self.c.push(name, SymbolKind::Type, lang, c, last);
        self.members(p.min(end), end, true, word == "implementation");
        next
    }

    /// The declarations in `[lo, hi)`, outside a block (`inside` false) or
    /// inside one: methods and properties, and C code between them.
    fn members(&mut self, lo: usize, hi: usize, inside: bool, defines: bool) {
        let mut from = lo;
        let mut c = lo;
        while c < hi {
            if self.method_start(c, from) {
                // Methods outside a block: a file included in one.
                if let Some(next) = self.method(c, hi, defines || !inside) {
                    self.c_code(from, c);
                    // `from` moves with `c`: each range is scanned once.
                    c = next;
                    from = next;
                    continue;
                }
            }
            // Not the `@` of an expression (`@"a"`, `@[a]`, `@(1)`,
            // `@selector(a)`, `@protocol(P)`): that is part of the C code.
            if self.member_word(c) {
                self.c_code(from, c);
                c = if inside && self.at(c, "property") {
                    self.property(c, hi)
                } else if [
                    "property",
                    "synthesize",
                    "dynamic",
                    "class",
                    "import",
                    "protocol",
                    "compatibility_alias",
                ]
                .iter()
                .any(|w| self.at(c, w))
                {
                    (c..hi).find(|&k| self.text(k) == ";").unwrap_or(hi - 1) + 1
                } else {
                    (c + 2).min(hi)
                };
                from = c;
                continue;
            }
            c = self.any_group(c, hi).map_or(c + 1, |close| close + 1);
        }
        self.c_code(from, hi);
    }

    /// Whether an `@` word at `c` is a statement, not part of an
    /// expression.
    fn member_word(&self, c: usize) -> bool {
        MEMBER_WORDS.iter().any(|w| self.at(c, w)) || self.at(c, "protocol") && self.is_ident(c + 2)
    }

    /// Whether a method starts at `c`: a `-` or `+` that starts a line (or
    /// follows a `;` or `}`), then a type or a name.
    fn method_start(&self, c: usize, from: usize) -> bool {
        if !matches!(self.text(c), "-" | "+") || self.c.tok(c).class == TokenClass::Literal {
            return false;
        }
        let after = c == from || matches!(self.text(c - 1), ";" | "}");
        let line =
            self.c.new_line(c) && (c == 0 || self.is_ident(c - 1) || self.text(c - 1) == ")");
        (after || line) && (self.text(c + 1) == "(" || self.is_ident(c + 1))
    }

    /// The method at `c`, a definition or (`defines` false) a declaration;
    /// returns where to go on, or `None` when it is no method.
    fn method(&mut self, c: usize, hi: usize, defines: bool) -> Option<usize> {
        let lang = if self.text(c) == "+" {
            "class_method"
        } else {
            "method"
        };
        let mut k = c + 1;
        if self.text(k) == "(" {
            k = self.group(k, "(", hi)? + 1;
        }
        let (name, mut e) = self.selector(k, hi)?;
        // To its body or `;`, past attributes and `, ...`.
        let mut body = None;
        while e < hi {
            match self.text(e) {
                ";" => {
                    // `- (void)f; { ... }` is a definition.
                    if defines && self.text(e + 1) == "{" && e + 1 < hi {
                        e += 1;
                        continue;
                    }
                    break;
                }
                "{" => {
                    body = Some(e);
                    break;
                }
                "}" | "@" => break,
                "-" | "+" if self.c.new_line(e) => break,
                _ => e = self.any_group(e, hi).map_or(e + 1, |close| close + 1),
            }
        }
        if let Some(open) = body {
            // One that does not close ends before the next method.
            let close = self
                .group(open, "{", hi)
                .unwrap_or_else(|| self.marks.next_method[open].min(hi) - 1);
            self.c.push(name, SymbolKind::Method, lang, c, close);
            return Some(close + 1);
        }
        let semi = e < hi && self.text(e) == ";";
        let last = if semi { e } else { e - 1 };
        // `#if A` `- (void)a` `#else` `- (void)b` `#endif` `{ ... }`: the
        // first header has its body after the second.
        let shares_body = !semi && e < hi && matches!(self.text(e), "-" | "+");
        if !defines || shares_body {
            self.c.push(name, SymbolKind::Method, lang, c, last);
        }
        Some(last + 1)
    }

    /// The selector starting at `k`, and where the tokens after it start.
    fn selector(&self, mut k: usize, hi: usize) -> Option<(String, usize)> {
        let mut name = String::new();
        if k >= hi {
            return None;
        }
        if self.is_ident(k) {
            name.push_str(self.text(k));
            k += 1;
        }
        if k >= hi || self.text(k) != ":" {
            return (!name.is_empty()).then_some((name, k));
        }
        loop {
            // At a `:`: an argument.
            name.push(':');
            k += 1;
            if let Some(close) = self.group(k, "(", hi) {
                k = close + 1;
            }
            // Attributes before its name (`__unused x`).
            while k + 1 < hi
                && self.is_ident(k)
                && self.is_attribute(k)
                && (self.is_ident(k + 1) || self.text(k + 1) == "(")
            {
                k = self.group(k + 1, "(", hi).map_or(k + 1, |close| close + 1);
            }
            if k < hi && self.is_ident(k) {
                k += 1;
            }
            // The next part, past attributes after the name.
            loop {
                if k >= hi {
                    return Some((name, hi));
                }
                if self.text(k) == ":" {
                    break;
                }
                if !self.is_ident(k) {
                    return Some((name, k));
                }
                if self.text(k + 1) == ":" && k + 1 < hi {
                    name.push_str(self.text(k));
                    k += 1;
                    break;
                }
                k = self.group(k + 1, "(", hi).map_or(k + 1, |close| close + 1);
            }
        }
    }

    /// `__unused`, `__attribute__`, `NS_NOESCAPE`: no name of an argument
    /// when another word follows.
    fn is_attribute(&self, c: usize) -> bool {
        self.text(c).starts_with("__") || (self.c.is_caps(c) && self.text(c).contains('_'))
    }

    /// The `@property` at `c`; returns where to go on.
    fn property(&mut self, c: usize, hi: usize) -> usize {
        let mut k = c + 2;
        if let Some(close) = self.group(k, "(", hi) {
            k = close + 1;
        }
        let mut first = c;
        let mut angle = 0usize;
        // The declarator so far: names after the last `*` (or all), a block
        // or function pointer's name.
        let mut words: Vec<usize> = Vec::new();
        let mut star = false;
        let mut pointer = None;
        loop {
            let end = k >= hi || self.text(k) == "@" || self.c.new_line(k) && self.method_like(k);
            let t = if end { ";" } else { self.text(k) }.to_string();
            let t = t.as_str();
            match t {
                ";" | "," if angle == 0 || t == ";" => {
                    // `id x NS_DEPRECATED`: a macro is no name.
                    while words.len() > 1 && self.is_attribute(words[words.len() - 1]) && !star {
                        words.pop();
                    }
                    let named = if star { words.first() } else { words.last() };
                    if let Some(n) = pointer.or(named.copied()) {
                        let last = if t == ";" && !end { k } else { k - 1 };
                        let name = self.text(n).to_string();
                        self.c
                            .push(name, SymbolKind::Variable, "property", first, last);
                    }
                    if t == ";" {
                        return if end { k.min(hi) } else { k + 1 };
                    }
                    (words, star, pointer) = (Vec::new(), false, None);
                    first = k + 1;
                }
                "<" => angle += 1,
                ">" => angle = angle.saturating_sub(1),
                "*" if angle == 0 => {
                    star = true;
                    words.clear();
                }
                "(" => {
                    let Some(close) = self.group(k, "(", hi) else {
                        k += 1;
                        continue;
                    };
                    if matches!(self.text(k + 1), "^" | "*") {
                        // `void (^name)(int)`
                        pointer = pointer.or((k + 2..close)
                            .find(|&p| self.is_ident(p) && !QUALIFIERS.contains(&self.text(p))));
                    } else if pointer.is_none() && words.last() == Some(&(k - 1)) {
                        // `__attribute__((x))`, `API_AVAILABLE(...)`
                        words.pop();
                    }
                    k = close;
                }
                "[" | "{" => k = self.any_group(k, hi).unwrap_or(k),
                _ if angle == 0 && self.is_ident(k) && !QUALIFIERS.contains(&t) => words.push(k),
                _ => {}
            }
            k += 1;
        }
    }

    /// A `-` or `+` before a type.
    fn method_like(&self, c: usize) -> bool {
        matches!(self.text(c), "-" | "+") && self.text(c + 1) == "("
    }
}

#[cfg(test)]
mod tests;
