//! The C and C++ declarations of an Objective-C file: a token-stream
//! scanner over a range of code tokens, with the rules of `graph-lang-c`
//! (this crate depends only on `graph-core`, so it has its own copy) and
//! these differences: brackets of each kind are matched on their own;
//! `NS_ENUM(type, Name) { ... }` and its kin declare an enum; a declaration
//! marked `..._EXPORT` or `..._EXTERN` is an `extern` one; a constant
//! pointer (`NSString *const kName`) is a constant; an all-caps name with no
//! return type before its `(...) {` is a macro, not a function; and an
//! out-of-line member (`Box::area`) has its class as owner.
use graph_core::scan::{span_between, NestedEnds, Step};
use graph_core::{SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// `(c, hi)` -> `expression_end` from `c`.
type ExprMemo = RefCell<HashMap<(usize, usize), Option<(usize, usize)>>>;

/// Nesting depth past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

/// C keywords (C11 and C23).
pub(crate) const C_KEYWORDS: &[&str] = &[
    "auto",
    "break",
    "case",
    "char",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extern",
    "float",
    "for",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "register",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "typedef",
    "union",
    "unsigned",
    "void",
    "volatile",
    "while",
    "_Alignas",
    "_Alignof",
    "_Atomic",
    "_BitInt",
    "_Bool",
    "_Complex",
    "_Decimal128",
    "_Decimal32",
    "_Decimal64",
    "_Generic",
    "_Imaginary",
    "_Noreturn",
    "_Static_assert",
    "_Thread_local",
    "alignas",
    "alignof",
    "bool",
    "constexpr",
    "false",
    "nullptr",
    "static_assert",
    "thread_local",
    "true",
    "typeof",
    "typeof_unqual",
];

/// C++20 keywords and alternative operator tokens. Contextual words
/// (`override`, `final`, `import`, `module`) stay identifiers.
pub(crate) const CPP_KEYWORDS: &[&str] = &[
    "alignas",
    "alignof",
    "and",
    "and_eq",
    "asm",
    "auto",
    "bitand",
    "bitor",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "char8_t",
    "char16_t",
    "char32_t",
    "class",
    "compl",
    "concept",
    "const",
    "consteval",
    "constexpr",
    "constinit",
    "const_cast",
    "continue",
    "co_await",
    "co_return",
    "co_yield",
    "decltype",
    "default",
    "delete",
    "do",
    "double",
    "dynamic_cast",
    "else",
    "enum",
    "explicit",
    "export",
    "extern",
    "false",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "mutable",
    "namespace",
    "new",
    "noexcept",
    "not",
    "not_eq",
    "nullptr",
    "operator",
    "or",
    "or_eq",
    "private",
    "protected",
    "public",
    "register",
    "reinterpret_cast",
    "requires",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "static_assert",
    "static_cast",
    "struct",
    "switch",
    "template",
    "this",
    "thread_local",
    "throw",
    "true",
    "try",
    "typedef",
    "typeid",
    "typename",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "wchar_t",
    "while",
    "xor",
    "xor_eq",
];

pub(crate) enum Level {
    /// File, namespace or `extern "C"` body.
    File,
    /// Body of the named struct/class/union.
    Class(String),
}

const TYPE_KEYWORDS: &[&str] = &["struct", "class", "union", "enum"];
const ACCESS: &[&str] = &[
    "public",
    "private",
    "protected",
    "signals",
    "slots",
    "Q_SIGNALS",
    "Q_SLOTS",
];
/// Words whose `(` is not a parameter list.
const NOT_CALLS: &[&str] = &[
    "__attribute__",
    "__declspec",
    "alignas",
    "_Alignas",
    "decltype",
    "noexcept",
    "throw",
    "requires",
    "__asm__",
    "__asm",
    "asm",
    "sizeof",
    "alignof",
    "_Alignof",
    "typeof",
    "__typeof__",
];

pub(crate) struct Scanner<'a> {
    pub(crate) tokens: &'a [TokenDecl],
    /// Indices into `tokens` of code tokens.
    pub(crate) code: &'a [usize],
    pub(crate) out: Vec<SymbolDecl>,
    pub(crate) cpp: bool,
    /// For each code position, the code position of its matching closer.
    pub(crate) pairs: &'a [Option<usize>],
    /// Current body nesting depth (see [`MAX_DEPTH`]).
    pub(crate) depth: usize,
    /// Memo of the forward scans, so that resynchronizing one token at a
    /// time over input with no terminator stays linear (#146).
    pub(crate) memo: Memo,
}

/// Results of forward scans that depend only on where they are (not on
/// where they started), keyed by position and the range end `hi`.
#[derive(Default)]
pub(crate) struct Memo {
    /// `(c, hi, flags)`: `header_end`, reaching `c` with these flags, fails.
    header_fails: RefCell<HashSet<(usize, usize, u8)>>,
    /// `(c, hi)` -> [`Scanner::expression_end`] from `c`.
    expr: ExprMemo,
    /// `(c, hi)` -> [`Scanner::semi_after_block`] from `c`.
    semi: RefCell<HashMap<(usize, usize), Option<usize>>>,
    /// `(open, hi)` -> [`Scanner::angle_end`].
    angle: NestedEnds,
}

/// How a declaration header ended.
enum End {
    /// `{` at `open`, closed at `close` (`hi` if unmatched); `last` is the
    /// last token of the declaration (`close`, or a trailing `;`).
    Block {
        open: usize,
        close: usize,
        last: usize,
    },
    /// `;` at `at`.
    Semi { at: usize },
}

impl Scanner<'_> {
    pub(crate) fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    pub(crate) fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    pub(crate) fn is_ident(&self, c: usize) -> bool {
        self.tok(c).class == TokenClass::Identifier
    }

    /// An all-caps identifier such as `MY_MACRO` (at least two characters).
    pub(crate) fn is_caps(&self, c: usize) -> bool {
        let t = self.text(c);
        self.is_ident(c)
            && t.len() > 1
            && t.chars().any(|ch| ch.is_ascii_uppercase())
            && t.chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
    }

    /// Whether the token at `c` starts a line.
    pub(crate) fn new_line(&self, c: usize) -> bool {
        c == 0 || self.tok(c).span.start_line > self.tok(c - 1).span.end_line
    }

    /// Code position of the token matching the delimiter at `c`.
    pub(crate) fn close_of(&self, c: usize) -> Option<usize> {
        self.pairs[c]
    }

    /// `::` made of the tokens at `c` and `c + 1`.
    fn is_scope(&self, c: usize, hi: usize) -> bool {
        c + 1 < hi
            && self.text(c) == ":"
            && self.text(c + 1) == ":"
            && self.tok(c).span.end == self.tok(c + 1).span.start
    }

    /// A `<` at `c` that opens template arguments, Objective-C type
    /// arguments (`NSArray<NSString *> *a`) or a protocol list (`id<P> p`).
    /// Only asked in the head of a declaration, which compares nothing.
    fn opens_angle(&self, c: usize, lo: usize) -> bool {
        self.text(c) == "<" && c > lo && (self.is_ident(c - 1) && self.text(c - 1) != "operator")
    }

    /// The `>` closing the `<` at `open`, skipping bracket groups; `None`
    /// on `;`, `{`, `}` or the end of the range.
    ///
    /// Memoized ([`NestedEnds`]), so looking up every `<` of a long
    /// unclosed run (`template <` x 100k) stays linear.
    fn angle_end(&self, open: usize, hi: usize) -> Option<usize> {
        self.memo.angle.find(open, hi, |c| match self.text(c) {
            "<" => Step::Open,
            ">" => Step::Close,
            "(" | "[" => Step::Skip(self.close_of(c).filter(|&x| x < hi)),
            ";" | "{" | "}" => Step::Stop,
            _ => Step::Other,
        })
    }

    /// Declarations in code positions `[lo, hi)`.
    pub(crate) fn body(&mut self, lo: usize, hi: usize, level: &Level) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, level);
        self.depth -= 1;
    }

    fn body_inner(&mut self, lo: usize, hi: usize, level: &Level) {
        let mut c = lo;
        while c < hi {
            match self.text(c) {
                ";" | "}" | ")" | "]" => {
                    c += 1;
                    continue;
                }
                a if self.cpp && matches!(level, Level::Class(_)) && ACCESS.contains(&a) => {
                    while c < hi && ACCESS.contains(&self.text(c)) {
                        c += 1;
                    }
                    if c < hi && self.text(c) == ":" && !self.is_scope(c, hi) {
                        c += 1;
                    }
                    continue;
                }
                // A name alone on its line before an `@` word (a macro such
                // as `NS_ASSUME_NONNULL_BEGIN`).
                _ if c + 1 < hi
                    && self.text(c + 1) == "@"
                    && self.new_line(c + 1)
                    && self.is_ident(c)
                    && (c == lo || self.new_line(c)) =>
                {
                    c += 1;
                    continue;
                }
                // A macro invocation alone on its line (`MACRO(args)` or a
                // bare `MACRO` followed by another macro), as used for
                // pragmas and export markers: not part of the next
                // declaration.
                _ if self.is_caps(c) => {
                    let after = if c + 1 < hi && self.text(c + 1) == "(" {
                        self.close_of(c + 1).filter(|&x| x < hi).map(|x| x + 1)
                    } else if c + 1 < hi
                        && (self.is_caps(c + 1)
                            // `NS_ASSUME_NONNULL_BEGIN` alone on its line.
                            || (self.text(c).contains('_')
                                && self.is_ident(c + 1)
                                && self.new_line(c + 1)))
                    {
                        Some(c + 1)
                    } else {
                        None
                    };
                    if let Some(a) = after {
                        let own_line = a >= hi
                            || (self.tok(a).span.start_line > self.tok(a - 1).span.end_line
                                && self.text(a) != "{");
                        if own_line && (c == lo || self.new_line(c)) {
                            c = a;
                            continue;
                        }
                    }
                }
                // `@class A;`, `@import M;`, ...: no C declaration.
                "@" => {
                    while c < hi && self.text(c) != ";" {
                        c += 1;
                    }
                    continue;
                }
                // extern "C" { ... }: transparent.
                "extern"
                    if c + 2 < hi
                        && self.tok(c + 1).class == TokenClass::Literal
                        && self.text(c + 2) == "{" =>
                {
                    let close = self.close_of(c + 2).filter(|&x| x < hi).unwrap_or(hi);
                    self.body(c + 3, close, level);
                    c = close + 1;
                    continue;
                }
                _ => {}
            }
            let Some((end, next)) = self.header_end(c, hi) else {
                // Unbalanced input: resynchronize one token later.
                c += 1;
                continue;
            };
            self.declaration(c, &end, level);
            c = next;
        }
    }

    /// Find where the declaration starting at `start` ends. Returns the end
    /// and the code position after it; `None` if input is unbalanced or ends.
    ///
    /// Past `start`, the scan depends only on the position, `hi` and its
    /// four flags, so a failed scan records every state it passed through
    /// and a later scan reaching one of them fails at once: the caller's
    /// resynchronize-one-token-later loop stays linear on input with no
    /// terminator (#146).
    fn header_end(&self, start: usize, hi: usize) -> Option<(End, usize)> {
        let mut visited = Vec::new();
        let r = self.header_end_scan(start, hi, &mut visited);
        if r.is_none() {
            self.memo
                .header_fails
                .borrow_mut()
                .extend(visited.into_iter().map(|(c, f)| (c, hi, f)));
        }
        r
    }

    fn header_end_scan(
        &self,
        start: usize,
        hi: usize,
        visited: &mut Vec<(usize, u8)>,
    ) -> Option<(End, usize)> {
        let mut c = start;
        let mut operator = false;
        let mut params = false;
        let mut init_list = false;
        let mut namespace = false;
        while c < hi {
            if c > start {
                let flags = u8::from(operator)
                    | u8::from(params) << 1
                    | u8::from(init_list) << 2
                    | u8::from(namespace) << 3;
                if self.memo.header_fails.borrow().contains(&(c, hi, flags)) {
                    return None;
                }
                visited.push((c, flags));
            }
            match self.text(c) {
                "template" if c + 1 < hi && self.text(c + 1) == "<" => {
                    c = self.angle_end(c + 1, hi)? + 1;
                }
                "<" if !operator && self.opens_angle(c, start) => match self.angle_end(c, hi) {
                    Some(close) => c = close + 1,
                    None => c += 1,
                },
                "(" | "[" => {
                    if self.text(c) == "(" && (operator || self.is_param_paren(c, start)) {
                        params = true;
                    }
                    c = self.close_of(c)? + 1;
                }
                "operator" => {
                    operator = true;
                    c += 1;
                }
                "namespace" => {
                    namespace = true;
                    c += 1;
                }
                ":" if self.cpp && params && !self.is_scope(c, hi) => {
                    init_list = true;
                    c += 1;
                }
                ":" if self.is_scope(c, hi) => c += 2,
                "=" if !operator => {
                    let (at, after) = self.expression_end(c, hi)?;
                    return Some((End::Semi { at }, after));
                }
                "{" => {
                    // A brace initializer in a constructor's init list.
                    if init_list && c > start && (self.is_ident(c - 1) || self.text(c - 1) == ">") {
                        c = self.close_of(c)? + 1;
                        continue;
                    }
                    let close = match self.close_of(c) {
                        Some(close) if close < hi => close,
                        // Unmatched: runs to the end of the enclosing range.
                        _ => {
                            let end = End::Block {
                                open: c,
                                close: hi,
                                last: hi - 1,
                            };
                            return Some((end, hi));
                        }
                    };
                    let block = |last| End::Block {
                        open: c,
                        close,
                        last,
                    };
                    if params || namespace {
                        return Some((block(close), close + 1));
                    }
                    // A type body or brace initializer: runs to its `;`.
                    if let Some(k) = self.semi_after_block(close + 1, hi) {
                        return Some((block(k), k + 1));
                    }
                    return Some((block(close), close + 1));
                }
                ";" => return Some((End::Semi { at: c }, c + 1)),
                "}" => return None,
                _ => c += 1,
            }
        }
        None
    }

    /// Whether the `(` at `c` is a parameter list: it follows a name (not
    /// an attribute-like keyword) or the `>` of template arguments.
    fn is_param_paren(&self, c: usize, lo: usize) -> bool {
        c > lo
            && ((self.is_ident(c - 1) && !NOT_CALLS.contains(&self.text(c - 1)))
                || self.text(c - 1) == ">")
    }

    /// From an `=` at `c`, the `;` ending the expression (groups skipped).
    /// Returns (`;` position, next).
    /// Memoized by position (every position the scan passes has the same
    /// answer), so repeated calls over one unterminated run stay linear.
    fn expression_end(&self, c: usize, hi: usize) -> Option<(usize, usize)> {
        let mut visited = Vec::new();
        let r = self.expression_end_scan(c, hi, &mut visited);
        let mut memo = self.memo.expr.borrow_mut();
        for v in visited {
            memo.insert((v, hi), r);
        }
        r
    }

    fn expression_end_scan(
        &self,
        mut c: usize,
        hi: usize,
        visited: &mut Vec<usize>,
    ) -> Option<(usize, usize)> {
        while c < hi {
            if let Some(&r) = self.memo.expr.borrow().get(&(c, hi)) {
                return r;
            }
            visited.push(c);
            match self.text(c) {
                "(" | "[" | "{" => c = self.close_of(c)? + 1,
                ";" => return Some((c, c + 1)),
                "}" => return None,
                _ => c += 1,
            }
        }
        None
    }

    /// After a type body or brace initializer closing before `c`, the `;`
    /// ending it (groups skipped); `None` at a `}`, an unmatched group or
    /// the end of the range. Memoized like [`Scanner::expression_end`].
    fn semi_after_block(&self, mut c: usize, hi: usize) -> Option<usize> {
        let mut visited = Vec::new();
        let r = loop {
            if c >= hi {
                break None;
            }
            if let Some(&r) = self.memo.semi.borrow().get(&(c, hi)) {
                break r;
            }
            visited.push(c);
            match self.text(c) {
                "(" | "[" | "{" => match self.close_of(c) {
                    Some(x) if x < hi => c = x + 1,
                    _ => break None,
                },
                ";" => break Some(c),
                "}" => break None,
                _ => c += 1,
            }
        };
        let mut memo = self.memo.semi.borrow_mut();
        for v in visited {
            memo.insert((v, hi), r);
        }
        r
    }

    fn words(&self, lo: usize, hi: usize) -> impl Iterator<Item = &str> + '_ {
        (lo..hi).map(move |c| self.text(c))
    }

    pub(crate) fn push(
        &mut self,
        name: String,
        kind: SymbolKind,
        lang: &str,
        first: usize,
        last: usize,
    ) {
        let span = span_between(&self.tok(first).span, &self.tok(last).span);
        self.out.push(SymbolDecl {
            owner: None,
            name,
            kind,
            lang_kind: Some(lang.to_string()),
            span,
        });
    }

    /// Record the declaration starting at `start` (and recurse into bodies).
    fn declaration(&mut self, start: usize, end: &End, level: &Level) {
        let (head_end, last) = match *end {
            End::Block { open, last, .. } => (open, last),
            End::Semi { at } => (at, at),
        };
        // Skip `template <...>` prefixes and `[[attributes]]`.
        let mut h = start;
        while h < head_end {
            if self.text(h) == "template" && h + 1 < head_end && self.text(h + 1) == "<" {
                match self.angle_end(h + 1, head_end) {
                    Some(close) => h = close + 1,
                    None => return,
                }
            } else if self.text(h) == "[" {
                match self.close_of(h) {
                    Some(close) if close < head_end => h = close + 1,
                    _ => return,
                }
            } else {
                break;
            }
        }
        if h >= head_end {
            return;
        }
        let in_class = matches!(level, Level::Class(_));

        // namespace A::B { ... }
        if self.cpp && (h..head_end).take(2).any(|c| self.text(c) == "namespace") {
            if let End::Block { open, close, .. } = *end {
                let ns = (h..head_end)
                    .find(|&c| self.text(c) == "namespace")
                    .unwrap_or(h);
                let name: String = self.words(ns + 1, open).collect();
                if !name.is_empty() {
                    self.push(name, SymbolKind::Module, "namespace", start, last);
                }
                self.body(open + 1, close, &Level::File);
            }
            return;
        }
        if self
            .words(h, head_end)
            .any(|w| w == "friend" || w == "static_assert")
        {
            return;
        }
        // using X = ...;
        if self.cpp && self.text(h) == "using" {
            if h + 2 < head_end && self.is_ident(h + 1) && self.text(h + 2) == "=" {
                let name = self.text(h + 1).to_string();
                self.push(name, SymbolKind::Type, "using", start, last);
            }
            return;
        }
        let kw = self.top_level_keyword(h, head_end);
        // typedef ...;
        if let (Some((name, group)), End::Block { open, close, .. }) =
            (self.macro_enum(h, head_end), end)
        {
            // `typedef NS_ENUM(NSInteger, Name) { ... }`
            self.enumerators(open + 1, *close);
            if let Some(n) = name.filter(|&n| n < group) {
                let name = self.text(n).to_string();
                self.push(name, SymbolKind::Type, "enum", start, last);
            }
            return;
        }
        if self.words(h, head_end).any(|w| w == "typedef") {
            let name = match *end {
                End::Block { close, last, .. } if close < last => {
                    self.declarator_name(close + 1, last, close + 1)
                }
                End::Block { .. } => None,
                End::Semi { at } => self.declarator_name(h, at, h + 1),
            };
            if let End::Block { open, close, .. } = *end {
                if let Some(kw) = kw {
                    self.type_body(kw, open, close, kw, close.min(last));
                }
            }
            if let Some(n) = name {
                let name = self.text(n).to_string();
                self.push(name, SymbolKind::Type, "typedef", start, last);
            }
            return;
        }
        let (paren, eq, op) = self.find_params(h, head_end);
        // struct / class / union / enum with a body.
        if let (End::Block { open, close, .. }, None, Some(kw)) = (end, paren, kw) {
            self.type_body(kw, *open, *close, start, last);
            return;
        }
        if let Some(p) = paren {
            if !self.cpp && in_class {
                return;
            }
            if matches!(end, End::Semi { .. }) && !in_class {
                return; // a prototype
            }
            self.callable(h, p, op, level, start, last);
            return;
        }
        // Variables and fields.
        if !self.cpp && in_class {
            return;
        }
        let words_end = match *end {
            End::Block { open, .. } => open,
            End::Semi { at } => eq.unwrap_or(at),
        };
        let external = |w: &str| w == "extern" || w.ends_with("_EXPORT") || w.ends_with("_EXTERN");
        if !in_class && self.words(h, words_end).any(external) {
            return;
        }
        let Some(n) = self.declarator_name(h, words_end, h + 1) else {
            return;
        };
        // `struct S;`, `enum E : int;`: forward declarations.
        if kw.is_some_and(|k| {
            n == k + 1 || (n == k + 2 && matches!(self.text(k + 1), "class" | "struct"))
        }) {
            return;
        }
        let constant = self.is_constant(h, n);
        let (kind, lang) = match (constant, in_class) {
            (true, _) => (SymbolKind::Constant, "const"),
            (false, true) => (SymbolKind::Variable, "field"),
            (false, false) => (SymbolKind::Variable, "variable"),
        };
        let name = self.text(n).to_string();
        self.push(name, kind, lang, start, last);
    }

    /// The enum macro (`NS_ENUM`, `NS_OPTIONS`, `CF_ENUM`, ...) called in
    /// the declaration head `[lo, hi)`: the name it is given (the last word
    /// of its arguments, when there are two) and the end of its arguments.
    fn macro_enum(&self, lo: usize, hi: usize) -> Option<(Option<usize>, usize)> {
        let m = (lo..hi).take(8).find(|&c| {
            let t = self.text(c);
            self.is_ident(c)
                && (t.ends_with("_ENUM") || t.ends_with("_OPTIONS"))
                && c + 1 < hi
                && self.text(c + 1) == "("
        })?;
        let close = self.close_of(m + 1).filter(|&x| x < hi)?;
        let named = (m + 2..close).any(|c| self.text(c) == ",") && self.is_ident(close - 1);
        Some((named.then_some(close - 1), close))
    }

    /// Whether the declaration head `[lo, n)` before the name `n` makes a
    /// constant: `constexpr`, or a top-level `const` (outside template
    /// arguments) with no pointer or reference declarator after it.
    fn is_constant(&self, lo: usize, n: usize) -> bool {
        let mut konst = false;
        let mut c = lo;
        while c < n {
            match self.text(c) {
                "constexpr" => return true,
                "const" => konst = true,
                "*" | "&" => konst = false,
                "<" if self.opens_angle(c, lo) => {
                    if let Some(x) = self.angle_end(c, n) {
                        c = x;
                    }
                }
                _ => {}
            }
            c += 1;
        }
        konst
    }

    /// The first `struct`/`class`/`union`/`enum` in `[lo, hi)` outside
    /// bracket groups.
    fn top_level_keyword(&self, lo: usize, hi: usize) -> Option<usize> {
        let mut c = lo;
        while c < hi {
            match self.text(c) {
                "(" | "[" => c = self.close_of(c).filter(|&x| x < hi)? + 1,
                t if TYPE_KEYWORDS.contains(&t) => {
                    return (t != "class" || self.cpp).then_some(c);
                }
                _ => c += 1,
            }
        }
        None
    }

    /// Record a type with keyword at `kw` and body `open..close`, spanning
    /// `first..=last`, and scan its body.
    fn type_body(&mut self, kw: usize, open: usize, close: usize, first: usize, last: usize) {
        // The name is the last identifier before `{`, a base clause `:` or
        // template arguments `<`, skipping `final` and attribute groups.
        let mut name = None;
        let mut c = kw + 1;
        while c < open {
            match self.text(c) {
                "class" | "struct" | "final" | "sealed" => c += 1,
                "(" | "[" => match self.close_of(c) {
                    Some(x) if x < open => c = x + 1,
                    _ => break,
                },
                ":" if self.is_scope(c, open) => c += 2,
                ":" | "<" => break,
                _ => {
                    if self.is_ident(c) && !NOT_CALLS.contains(&self.text(c)) {
                        name = Some(c);
                    }
                    c += 1;
                }
            }
        }
        let is_enum = self.text(kw) == "enum";
        if is_enum && open < close {
            // An anonymous enum has no symbol of its own: its enumerators
            // nest in whatever encloses it (a typedef, class or namespace).
            // Enumerators are pushed before their enum; the order does not
            // matter, as nesting comes from span containment (`extract`
            // sorts the symbols by span).
            self.enumerators(open + 1, close);
        }
        let Some(n) = name else {
            return;
        };
        let name = self.text(n).to_string();
        let kw_text = self.text(kw).to_string();
        let last = last.max(first);
        self.push(name.clone(), SymbolKind::Type, &kw_text, first, last);
        if !is_enum && open < close {
            self.body(open + 1, close, &Level::Class(name));
        }
    }

    /// The enumerators of an enum body `[lo, hi)` (#269): comma-separated
    /// `NAME [[attrs]] = expr` entries, each a `Constant` / `enumerator`
    /// spanning its first token through its last (attributes and
    /// initializer included). The name is the first identifier outside
    /// bracket groups (`__attribute__` and friends skipped). A name followed
    /// by `(` is a macro invocation (X-macro), not an enumerator: the group
    /// is skipped and the entry starts over after it, so in
    /// `LIST(X) E_LAST` the enumerator is `E_LAST`, spanning from itself.
    /// An unbalanced bracket ends the scan, dropping the entry it is in and
    /// the later enumerators.
    fn enumerators(&mut self, lo: usize, hi: usize) {
        let mut c = lo;
        while c < hi {
            let mut start = c;
            let mut name = None;
            while c < hi && self.text(c) != "," {
                match self.text(c) {
                    "(" | "[" | "{" => {
                        let call = name == Some(c.wrapping_sub(1)) && self.text(c) == "(";
                        match self.close_of(c) {
                            Some(x) if x < hi => c = x + 1,
                            _ => return,
                        }
                        if call {
                            (start, name) = (c, None);
                        }
                        continue;
                    }
                    _ if name.is_none()
                        && self.is_ident(c)
                        && !NOT_CALLS.contains(&self.text(c)) =>
                    {
                        name = Some(c)
                    }
                    _ => {}
                }
                c += 1;
            }
            if let Some(n) = name {
                let text = self.text(n).to_string();
                self.push(text, SymbolKind::Constant, "enumerator", start, c - 1);
            }
            c += 1;
        }
    }

    /// Top-level `(` of the parameter list in `[h, hi)`, the first `=`
    /// before it, and the `operator` keyword if any.
    fn find_params(
        &self,
        h: usize,
        mut hi: usize,
    ) -> (Option<usize>, Option<usize>, Option<usize>) {
        let mut c = h;
        while c < hi {
            match self.text(c) {
                "operator" => {
                    let op = c;
                    c += 1;
                    // `operator()` names the call operator.
                    if c + 1 < hi && self.text(c) == "(" && self.text(c + 1) == ")" {
                        c += 2;
                    }
                    while c < hi && self.text(c) != "(" {
                        c += 1;
                    }
                    return ((c < hi).then_some(c), None, Some(op));
                }
                // `void (*signal(int))(int)`: the parameters are inside
                // the pointer declarator group; `int (*fp)(int)` has none.
                "(" if self.is_param_paren(c, h)
                    && c + 1 < hi
                    && matches!(self.text(c + 1), "*" | "&" | "^") =>
                {
                    match self.close_of(c) {
                        Some(x) if x < hi => {
                            hi = x;
                            c += 1;
                        }
                        _ => return (None, None, None),
                    }
                }
                "(" if self.is_param_paren(c, h) => {
                    // `MACRO(type) name(...)`: a macro call before the
                    // declarator; the parameters are the later group.
                    let Some(close) = self.close_of(c).filter(|&x| x < hi) else {
                        return (Some(c), None, None);
                    };
                    let mut k = close + 1;
                    let mut named = false;
                    while k < hi {
                        if self.is_ident(k) && !NOT_CALLS.contains(&self.text(k)) {
                            named = true;
                            k += 1;
                        } else if matches!(self.text(k), "*" | "&") {
                            k += 1;
                        } else if self.is_scope(k, hi) {
                            k += 2;
                        } else if self.opens_angle(k, h) {
                            match self.angle_end(k, hi) {
                                Some(x) => k = x + 1,
                                None => break,
                            }
                        } else {
                            break;
                        }
                    }
                    if named && k < hi && self.text(k) == "(" && self.is_param_paren(k, h) {
                        c = k;
                        continue;
                    }
                    return (Some(c), None, None);
                }
                "<" if self.opens_angle(c, h) => match self.angle_end(c, hi) {
                    Some(x) => c = x + 1,
                    None => c += 1,
                },
                "(" | "[" | "{" => match self.close_of(c) {
                    Some(x) if x < hi => c = x + 1,
                    _ => return (None, None, None),
                },
                "=" => return (None, Some(c), None),
                _ => c += 1,
            }
        }
        (None, None, None)
    }

    /// A function or method whose parameter list opens at `p`.
    fn callable(
        &mut self,
        h: usize,
        p: usize,
        op: Option<usize>,
        level: &Level,
        first: usize,
        last: usize,
    ) {
        let (name, qual, hint) = if let Some(o) = op {
            // `operator ==`, `operator()`, `operator bool`: adjacent tokens
            // join without a space.
            let mut name = String::from("operator");
            for c in o + 1..p {
                if self.tok(c - 1).span.end != self.tok(c).span.start {
                    name.push(' ');
                }
                name.push_str(self.text(c));
            }
            (name, self.qualifier_before(o, h), "operator")
        } else {
            let Some(n) = self.name_before(p, h) else {
                return;
            };
            if n == h && self.is_caps(n) {
                return; // `TEST(...) { ... }`, `RCT_EXPORT_METHOD(...) { ... }`
            }
            let dtor = n > h && self.text(n - 1) == "~";
            let q = self.qualifier_before(if dtor { n - 1 } else { n }, h);
            let name = if dtor {
                format!("~{}", self.text(n))
            } else {
                self.text(n).to_string()
            };
            (name, q, if dtor { "destructor" } else { "" })
        };
        let owner = match level {
            Level::Class(o) => Some(o.clone()),
            Level::File => qual,
        };
        let lang = match &owner {
            _ if !hint.is_empty() => hint,
            Some(o) if *o == name => "constructor",
            Some(_) => "method",
            None => "function",
        };
        let kind = if owner.is_some() {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        };
        self.push(name, kind, lang, first, last);
        if matches!(level, Level::File) {
            if let Some(s) = self.out.last_mut() {
                s.owner = owner;
            }
        }
    }

    /// The identifier naming a declaration whose name ends before `end`,
    /// skipping trailing template arguments `<...>`.
    fn name_before(&self, end: usize, lo: usize) -> Option<usize> {
        let mut c = end.checked_sub(1)?;
        if c < lo {
            return None;
        }
        if self.text(c) == ">" {
            c = self.angle_start(c, lo)?.checked_sub(1)?;
            if c < lo {
                return None;
            }
        }
        self.is_ident(c).then_some(c)
    }

    /// The `<` matching the `>` at `close`, scanning back to `lo`.
    fn angle_start(&self, close: usize, lo: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut c = close;
        loop {
            match self.text(c) {
                ">" => depth += 1,
                "<" => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(c);
                    }
                }
                _ => {}
            }
            if c <= lo {
                return None;
            }
            c -= 1;
        }
    }

    /// For a name at `n` preceded by `Owner::` (or `Owner<T>::`), `Owner`.
    fn qualifier_before(&self, n: usize, lo: usize) -> Option<String> {
        if n < lo + 3 || !self.is_scope(n - 2, n) {
            return None;
        }
        let q = self.name_before(n - 2, lo)?;
        Some(self.text(q).to_string())
    }

    /// The name of the first declarator in `[lo, hi)`: the last identifier
    /// before a top-level `,`, `[`, `:` or `hi`, looking inside a
    /// `(*name)` group. Must be at `min` or later.
    fn declarator_name(&self, lo: usize, mut hi: usize, mut min: usize) -> Option<usize> {
        let mut c = lo;
        let mut name = None;
        while c < hi {
            match self.text(c) {
                "(" => {
                    let close = self.close_of(c).filter(|&x| x < hi)?;
                    if c + 1 < close && matches!(self.text(c + 1), "*" | "&" | "^") {
                        (c, hi, min, name) = (c + 1, close, c + 1, None);
                        continue;
                    }
                    if self.is_ident(c.checked_sub(1)?) {
                        break; // parameters after the name
                    }
                    c = close + 1;
                }
                "<" if self.opens_angle(c, lo) => match self.angle_end(c, hi) {
                    Some(x) => c = x + 1,
                    None => break,
                },
                ":" if self.is_scope(c, hi) => c += 2,
                "," | "[" | ":" | "{" | "=" => break,
                _ => {
                    if self.is_ident(c) {
                        name = Some(c);
                    }
                    c += 1;
                }
            }
        }
        name.filter(|&n| n >= min)
    }
}
