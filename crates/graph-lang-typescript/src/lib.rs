//! TypeScript extractor: the JavaScript scanner in its TypeScript mode
//! (`graph_lang_javascript::typescript_symbols`) plus a pass for the
//! declarations JavaScript does not have. A token-stream scanner, not a parser.
//!
//! | TypeScript | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | everything the JavaScript extractor finds (functions, classes, methods, arrow functions) | as JavaScript | as JavaScript |
//! | `abstract class Name {...}` | Type | `abstract_class` |
//! | typed class fields (`private x: T = ...;`) | Variable | `field` |
//! | method signatures (`abstract m(): void;`, overloads) | Method | `method` |
//! | `declare function f(): T;` and overloads, with or without the `;` | Function | `function` |
//! | `interface Name {...}` | Type | `interface` |
//! | `type Name<T> = ...;` | Type | `type` |
//! | `enum Name {...}` / `const enum` / `declare enum` | Type | `enum` |
//! | enum members (`A`, `B = 1 << 2`, `'a-b' = "x"`, `['c']`) | Constant | `enum_member` |
//! | `namespace A.B {...}` / `module A {...}` / `declare module "m" {...}` | Module | `namespace` / `module` |
//!
//! Spans run from the first keyword (`export`, `declare`, `abstract`, ...)
//! through the closing `}` (or a type alias's `;`, or the last token of its
//! type). As in JavaScript, a name with a `$` is taken whole, and a class
//! without a name is no symbol, but its members are. Decorators are ignored
//! (they are not part of any span). Not symbols: interface members,
//! `declare global`, overloads of arrow-typed variables.
//!
//! A declaration nested in [`MAX_DEPTH`] (64) or more others is not a
//! symbol; what follows the nest is found as usual.
//!
//! Enum members are separated by `,` or `;`. A member's span runs from its
//! name through its initializer; a quoted name is stored without its quotes,
//! and a quoted or computed member's declaration position falls back to its
//! span start. A type after `as` / `satisfies` is skipped whole
//! (`A = x as Foo<B, C>`), but any other `,` inside `<...>` in an initializer
//! (`A = f<B, C>()`) splits the member. An unbalanced bracket in an enum body
//! drops the members after it, and an enum whose body is never closed yields
//! neither the enum nor its members (unlike Java).
//!
//! TSX is scanned like TypeScript; JSX text that looks like a regex or
//! unbalanced braces can cut a scan short, never producing invalid spans or
//! `has_errors`.
use graph_core::scan::{code_index, span_between, NestedEnds, Step};
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use graph_lang_javascript::{in_longer_name, is_operand_word, keep_nested, name_end, TypeEnds};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

pub struct TypeScriptExtractor;

/// Tokenizer dialect used for TypeScript (the JavaScript one).
pub const TS_TOKENIZER: TokenizerOptions = TokenizerOptions::TYPESCRIPT;

impl Extractor for TypeScriptExtractor {
    fn language(&self) -> &str {
        "typescript"
    }

    fn extensions(&self) -> &[&str] {
        &["ts", "tsx", "mts", "cts"]
    }

    fn version(&self) -> String {
        // `kw1`: reserved words are classed `keyword` (#143).
        // `scan-3`: a type stops before the next statement and the merged
        // spans always nest (#203).
        // `scan-4`: `abstract new` types, `<T>(...) => T` generic function
        // types, decorators and statement words end types and expressions,
        // so the two scans no longer overlap (#213).
        // `em1`: enum members are symbols (#269).
        // `scan-5`: a decorator before a class member no longer eats the
        // member's name, so `@dec m() {}` is a method (#266).
        // `deep1`: symbols nest to `MAX_DEPTH` at most (#463).
        // `scan-6`: template literals nest (#472), a class header ends before
        // an enum (#475), and a word of the declaration before is no modifier
        // of the next (#476).
        // `scan-7`: a `{` in a type argument of a class header is not the
        // body, and what `scan-4` of JavaScript changes (#473).
        // `scan-8`: a function without a body needs no `;` (#481).
        format!("typescript-scan-8+kw1+em1+deep1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let mut tokens = tokenize_with(source, TS_TOKENIZER);
        let symbols = symbols(&tokens);
        // After the symbol scan, which reads identifiers as it always has.
        // TypeScript's own words (`interface`, `type`, `number`, ...) are
        // contextual and stay identifiers.
        graph_lang_javascript::mark_js_keywords(&mut tokens);
        Extraction {
            symbols,
            tokens,
            has_errors: false,
        }
    }
}

/// Symbols in TypeScript tokens (as produced with [`TS_TOKENIZER`]), in
/// source order (an enclosing symbol before what it contains).
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    symbols_and_drops(tokens).0
}

/// [`symbols`], plus how many symbols [`keep_nested`] dropped, so
/// tests can see a silent drop (#212).
fn symbols_and_drops(tokens: &[TokenDecl]) -> (Vec<SymbolDecl>, usize) {
    let (mut out, class_ends) = graph_lang_javascript::typescript_symbols(tokens);
    let code = code_index(tokens, &[TokenClass::Comment]);
    let closes = graph_core::scan::code_close_table(tokens, &code);
    let s = Scanner {
        tokens,
        code: &code,
        closes: &closes,
        types: TypeEnds::new(tokens, &code, &closes),
        generics: NestedEnds::new(),
        bodies: RefCell::default(),
        // (The larger one of two with the same start.)
        found: out
            .iter()
            .rev()
            .map(|s| (s.span.start, s.span.end))
            .collect(),
    };
    s.scan(&mut out, &class_ends);
    // The two scans are independent: should their symbols overlap, the store
    // must not see it (#203).
    let dropped = keep_nested(&mut out);
    (out, dropped)
}

/// Declarations nested in this many others or more are not reported (#463):
/// the store's work for a symbol grows with its depth. What follows the nest
/// is.
pub const MAX_DEPTH: usize = graph_lang_javascript::MAX_SYMBOL_DEPTH;

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    closes: &'a [Option<usize>],
    /// Type ends, sharing their memo across declarations.
    types: TypeEnds<'a>,
    /// Ends of generic lists.
    generics: NestedEnds,
    /// What [`Scanner::body_open`] found from each position.
    bodies: RefCell<HashMap<usize, Option<usize>>>,
    /// Start and end of what the JavaScript scan found.
    found: HashMap<u32, u32>,
}

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    /// Whether a name can start at `c`: a word, or the `$` of `$a`.
    fn is_name(&self, c: usize) -> bool {
        self.tok(c).class == TokenClass::Identifier || self.text(c) == "$"
    }

    /// End of the name at `c`.
    fn name_end(&self, c: usize) -> usize {
        name_end(c, self.code.len(), |c| self.tok(c))
    }

    /// The name of code tokens `c..end`.
    fn name(&self, c: usize, end: usize) -> String {
        (c..end).map(|c| self.text(c)).collect()
    }

    /// Whether the word at `c` is only a part of a name, as in `type$a`.
    fn in_longer_name(&self, c: usize) -> bool {
        in_longer_name(c, self.code.len(), |c| self.tok(c))
    }

    fn close_of(&self, c: usize) -> Option<usize> {
        self.closes[c]
    }

    /// Start of the declaration whose keyword is at `c`: back over its
    /// modifiers.
    fn start_of(&self, mut c: usize) -> usize {
        while c > 0 && self.is_modifier(c - 1) {
            c -= 1;
        }
        c
    }

    /// Whether the word at `c` is a modifier of the declaration that goes on
    /// after it.
    fn is_modifier(&self, c: usize) -> bool {
        (match self.text(c) {
            "export" | "default" => true,
            // A name, unless the declaration follows on its line.
            "declare" => self.tok(c).span.end_line == self.tok(c + 1).span.start_line,
            // Not the end of `[a] as const` on the line before.
            "const" => self.text(c + 1) == "enum",
            _ => false,
        }) && !self.in_longer_name(c)
            && !is_operand_word(c, |k| self.tok(k))
    }

    fn push(
        &self,
        out: &mut Vec<SymbolDecl>,
        name: String,
        kind: SymbolKind,
        lang: &str,
        span: (usize, usize),
    ) {
        out.push(SymbolDecl {
            owner: None,
            name,
            kind,
            lang_kind: Some(lang.into()),
            span: span_between(&self.tok(span.0).span, &self.tok(span.1).span),
        });
    }

    /// Every TypeScript-only declaration, at any depth. `out` holds what the
    /// JavaScript scan found, `class_ends` where the class bodies in it end.
    fn scan(&self, out: &mut Vec<SymbolDecl>, class_ends: &HashSet<u32>) {
        let hi = self.code.len();
        let mut enum_ends: HashSet<usize> = HashSet::new();
        // The ends of the groups around `c`, and whether each is the body of a
        // class, of an enum.
        let mut groups: Vec<(usize, bool, bool)> = Vec::new();
        for c in 0..hi {
            while groups.last().is_some_and(|&(end, ..)| end <= c) {
                groups.pop();
            }
            let (in_class, in_enum) = groups.last().map_or((false, false), |g| (g.1, g.2));
            if let Some(end) = self.close_of(c) {
                let class = self.text(c) == "{" && class_ends.contains(&self.tok(end).span.end);
                groups.push((end, class, enum_ends.contains(&end)));
            }
            if !matches!(
                self.text(c),
                "interface" | "type" | "enum" | "namespace" | "module"
            ) {
                continue;
            }
            // `a.type`, `@module`, `a is type`: a member access, a decorator
            // and an operand, not declarations.
            if c > 0 && matches!(self.text(c - 1), "." | "?." | "@")
                || is_operand_word(c, |k| self.tok(k))
            {
                continue;
            }
            // `class type ...`, `function module(...)`: a declared name, not
            // a keyword (#145: `class type A = {};` made a type alias that
            // ran past the class).
            // Not after a member of that name: `x = a.class`, then `enum B {}`.
            if c > 0
                && !(c > 1 && self.text(c - 2) == ".")
                && self.tok(c - 1).span.end_line == self.tok(c).span.start_line
                && matches!(
                    self.text(c - 1),
                    "class" | "interface" | "enum" | "function" | "namespace" | "module" | "type"
                )
            {
                continue;
            }
            if c + 1 >= hi || self.in_longer_name(c) {
                continue;
            }
            match self.text(c) {
                // Between the members of a class or an enum these words are
                // names, read as such with what follows.
                "interface" | "enum" | "namespace" | "module"
                    if (in_class || in_enum) && !self.stands_alone(c) => {}
                "type" if in_enum => {}
                // `(module: T): module is { a: U }`.
                "namespace" | "module"
                    if c > 0
                        && self.text(c + 1) == "is"
                        && matches!(self.text(c - 1), ":" | "asserts")
                        && self.tok(c - 1).span.end_line == self.tok(c).span.start_line => {}
                // Names, unless their own follows on the line: in a class
                // `type`, then `a = 1` on the next line, are two fields.
                "type" | "namespace" | "module"
                    if self.tok(c).span.end_line < self.tok(c + 1).span.start_line => {}
                "interface" => self.interface(c, hi, out),
                "type" => self.type_alias(c, hi, out),
                "enum" => enum_ends.extend(self.enum_decl(c, hi, out)),
                "namespace" | "module" => self.namespace(c, hi, out),
                _ => {}
            }
        }
    }

    /// Whether `c` starts `enum A {` where a member can start: the class or
    /// enum before it lacks its `}`, and no member ends within these three.
    fn stands_alone(&self, c: usize) -> bool {
        let same_line = |c: usize| self.tok(c - 1).span.end_line == self.tok(c).span.start_line;
        // (In a body, so there is a token before `c`, and after its name.)
        (matches!(self.text(c - 1), "{" | ";") || self.text(c - 1) == "}" && !same_line(c))
            && self.is_name(c + 1)
            && same_line(c + 1)
            && {
                let end = self.name_end(c + 1);
                self.code.len() > end && self.text(end) == "{" && same_line(end)
            }
    }

    /// The `>` closing the generic list opened by the `<` at `c`, groups and
    /// the `>` of a `=>` skipped. Memoized, so that a long run of `type a<`
    /// stays linear.
    fn generics_close(&self, c: usize, hi: usize) -> Option<usize> {
        let arrow = |c: usize| {
            self.text(c - 1) == "=" && self.tok(c - 1).span.end == self.tok(c).span.start
        };
        self.generics.find(c, hi, |c| match self.text(c) {
            "<" => Step::Open,
            ">" if !arrow(c) => Step::Close,
            "(" | "[" | "{" => Step::Skip(self.close_of(c)),
            ";" | ")" | "]" | "}" => Step::Stop,
            _ => Step::Other,
        })
    }

    /// The `{` opening a body after a header starting at `c`: generic lists
    /// and groups are skipped; `None` at `;`, `=`, a closer, the word of the
    /// next declaration or the end. What
    /// a scan passes has the same answer, which is remembered: a long run of
    /// `interface A ` stays linear.
    fn body_open(&self, mut c: usize, hi: usize) -> Option<usize> {
        let mut visited = Vec::new();
        let open = loop {
            if c >= hi {
                break None;
            }
            if let Some(&known) = self.bodies.borrow().get(&c) {
                break known;
            }
            visited.push(c);
            let group = match self.text(c) {
                "{" => break Some(c),
                "<" => self.generics_close(c, hi),
                "(" | "[" => self.close_of(c),
                ";" | "=" | ")" | "]" | "}" => None,
                // The next declaration, with a `{` of its own.
                "export" | "import" | "function" | "class" | "const" | "let" | "var" | "enum"
                | "interface"
                    if self.text(c - 1) != "." && !self.in_longer_name(c) =>
                {
                    None
                }
                _ => Some(c),
            };
            match group {
                Some(end) => c = end + 1,
                None => break None,
            }
        };
        let mut bodies = self.bodies.borrow_mut();
        bodies.extend(visited.into_iter().map(|c| (c, open)));
        open
    }

    fn interface(&self, kw: usize, hi: usize, out: &mut Vec<SymbolDecl>) {
        let name = kw + 1;
        if !self.is_name(name) {
            return;
        }
        let name_end = self.name_end(name);
        // `interface function f(): {} ...`: an interface without its name,
        // whose body would be the function's return type.
        if self.text(name) == "function" && name_end < hi && self.is_name(name_end) {
            return;
        }
        let Some(open) = self.body_open(name_end, hi) else {
            return;
        };
        let Some(close) = self.close_of(open) else {
            return;
        };
        self.push(
            out,
            self.name(name, name_end),
            SymbolKind::Type,
            "interface",
            (self.start_of(kw), close),
        );
    }

    fn type_alias(&self, kw: usize, hi: usize, out: &mut Vec<SymbolDecl>) {
        let name = kw + 1;
        if !self.is_name(name) {
            return;
        }
        let name_end = self.name_end(name);
        if name_end >= hi {
            return;
        }
        let mut eq = name_end;
        if self.text(eq) == "<" {
            let Some(close) = self.generics_close(eq, hi) else {
                return;
            };
            eq = close + 1;
        }
        if eq + 1 >= hi || self.text(eq) != "=" || self.text(eq + 1) == ">" {
            return;
        }
        let after = self.types.type_end(eq + 1, hi);
        let last = if after < hi && self.text(after) == ";" {
            after
        } else if after > eq + 1 {
            after - 1
        } else {
            return;
        };
        self.push(
            out,
            self.name(name, name_end),
            SymbolKind::Type,
            "type",
            (self.start_of(kw), last),
        );
    }

    /// Returns the end of the body.
    fn enum_decl(&self, kw: usize, hi: usize, out: &mut Vec<SymbolDecl>) -> Option<usize> {
        let name = kw + 1;
        if !self.is_name(name) {
            return None;
        }
        let open = self.name_end(name);
        if open >= hi || self.text(open) != "{" {
            return None;
        }
        let close = self.close_of(open)?;
        self.push(
            out,
            self.name(name, open),
            SymbolKind::Type,
            "enum",
            (self.start_of(kw), close),
        );
        self.enum_members(open + 1, close, out);
        Some(close)
    }

    /// Members of an enum body in code positions `[lo, hi)`: `Name = value`
    /// entries separated by `,` or `;`, where the name is an identifier, a quoted
    /// string (`'a-b'`, named without its quotes) or a computed `['a']` (named
    /// by its quoted string, else by its text). Each span runs from the name
    /// through the end of its initializer. Brackets in an initializer are
    /// skipped whole; an unbalanced one ends the scan (later members are
    /// dropped). A type after `as` / `satisfies` is skipped whole; any other
    /// `,` inside `<...>` (`f<A, B>()`) splits the member.
    fn enum_members(&self, lo: usize, hi: usize, out: &mut Vec<SymbolDecl>) {
        let mut c = lo;
        while c < hi {
            let start = c;
            while c < hi && !matches!(self.text(c), "," | ";") {
                // A class or function in an initializer (`class A implements
                // B, C {}`) is part of it.
                if let Some(&end) = self.found.get(&self.tok(c).span.start) {
                    let next = self
                        .code
                        .partition_point(|&k| self.tokens[k].span.start < end);
                    if c < next && next <= hi {
                        c = next;
                        continue;
                    }
                }
                match self.text(c) {
                    // `x as Foo<B, C>`: the type's commas do not split.
                    "as" | "satisfies" if c > start && !self.in_longer_name(c) => {
                        let end = self.types.type_end(c + 1, hi);
                        if end > c + 1 && end <= hi {
                            c = end;
                            continue;
                        }
                    }
                    "(" | "[" | "{" => match self.close_of(c).filter(|&p| p < hi) {
                        Some(close) => c = close,
                        None => return,
                    },
                    ")" | "]" | "}" => return,
                    _ => {}
                }
                c += 1;
            }
            if c > start {
                if let Some(name) = self.member_name(start) {
                    self.push(
                        out,
                        name,
                        SymbolKind::Constant,
                        "enum_member",
                        (start, c - 1),
                    );
                }
            }
            c += 1;
        }
    }

    /// The name of an enum member whose first token is at `c`.
    fn member_name(&self, c: usize) -> Option<String> {
        if self.is_name(c) {
            return Some(self.name(c, self.name_end(c)));
        }
        if let Some(name) = self.unquoted(c) {
            return Some(name);
        }
        if self.text(c) != "[" {
            return None;
        }
        let close = self.close_of(c)?;
        if close == c + 2 {
            if let Some(name) = self.unquoted(c + 1) {
                return Some(name);
            }
        }
        Some((c..=close).map(|k| self.text(k)).collect())
    }

    /// The contents of a quoted string literal at `c`.
    fn unquoted(&self, c: usize) -> Option<String> {
        if self.tok(c).class != TokenClass::Literal {
            return None;
        }
        let t = self.text(c);
        let quoted = t.len() >= 2
            && (t.starts_with('"') || t.starts_with('\'') || t.starts_with('`'))
            && t.ends_with(&t[..1]);
        quoted.then(|| t[1..t.len() - 1].to_string())
    }

    /// `namespace A.B {`, `module A {`, `declare module "m" {`.
    fn namespace(&self, kw: usize, hi: usize, out: &mut Vec<SymbolDecl>) {
        let mut c = kw + 1;
        let mut name = String::new();
        if self.tok(c).class == TokenClass::Literal {
            let t = self.text(c);
            let quoted =
                t.len() >= 2 && (t.starts_with('"') || t.starts_with('\'')) && t.ends_with(&t[..1]);
            if !quoted {
                return;
            }
            name.push_str(&t[1..t.len() - 1]);
            c += 1;
        } else {
            loop {
                if c >= hi || !self.is_name(c) {
                    return;
                }
                let end = self.name_end(c);
                name.push_str(&self.name(c, end));
                c = end;
                if c + 1 < hi && self.text(c) == "." {
                    name.push('.');
                    c += 1;
                    continue;
                }
                break;
            }
        }
        if c >= hi || self.text(c) != "{" || name.is_empty() {
            return;
        }
        let Some(close) = self.close_of(c) else {
            return;
        };
        let lang = self.text(kw).to_string();
        self.push(
            out,
            name,
            SymbolKind::Module,
            &lang,
            (self.start_of(kw), close),
        );
    }
}

#[cfg(test)]
mod tests;
