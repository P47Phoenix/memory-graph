//! Flow, the type syntax of `.js` files (#470): JavaScript mode only.
//!
//! Only files that show they use Flow are read this way ([`Scanner::shows_flow`]),
//! and even there only where plain JavaScript has a syntax error (a `:` after
//! a parameter list, two names in a row on one line, ...): the words `type`,
//! `opaque`, `interface`, `component`, `hook` and `declare` stay plain
//! identifiers everywhere else.
//!
//! Known limit: JSX text is not told from code, so a line of text in a Flow
//! file that spells a declaration (`<p>\n  type a = b\n</p>`) gives a symbol,
//! as `function f() {}` there does in any file. That symbol can reach past
//! the element, and then hides a declaration after it.
use super::{memo_on, Scanner, KEYWORDS};
use graph_core::scan::span_between;
use graph_core::{SymbolDecl, SymbolKind, TokenClass};

/// Words before a type operand (`typeof x`, `(x) => implies x is T`).
const PREFIX_WORDS: &[&str] = &[
    "keyof", "typeof", "infer", "readonly", "renders", "implies", "asserts",
];
/// Words between two type operands (`x is T`, `A extends B ? C : D`).
const INFIX_WORDS: &[&str] = &["is", "extends", "renders", "in", "as"];

impl Scanner<'_> {
    /// Whether code token `c` is `text` and lies before `hi`.
    pub(super) fn at(&self, c: usize, hi: usize, text: &str) -> bool {
        c < hi && self.text(c) == text
    }

    /// Whether the file shows it uses Flow: an `@flow` or `@noflow` comment
    /// before the code (or among the `'use strict';` directives it starts
    /// with, as Flow reads it), or a statement outside all brackets that only Flow
    /// has, `import type`, `export type` (or `opaque`, `interface`, ...) or
    /// `declare`. Annotations alone do not count: JSX text can look like one.
    pub(super) fn shows_flow(&self) -> bool {
        // The code starts after a `#!` line and the strings and `;` that Flow's
        // docblock parser (`get_first_comment_contents`) skips.
        let first = self.code.iter().find(|&&i| {
            let t = &self.tokens[i];
            let hashbang = self.tokens[0].text.starts_with('#')
                && t.span.start_line == self.tokens[0].span.start_line;
            !(hashbang || t.text == ";" || t.text.starts_with(['"', '\'']))
        });
        let pragma = |text: &str| {
            text.split('@').skip(1).any(|w| {
                let w = w.strip_prefix("no").unwrap_or(w);
                w.strip_prefix("flow")
                    .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
            })
        };
        if self.tokens[..first.map_or(self.tokens.len(), |&i| i)]
            .iter()
            .any(|t| t.class == TokenClass::Comment && pragma(&t.text))
        {
            return true;
        }
        let hi = self.code.len();
        let mut c = 0;
        // Just past the head of an `if (...)`, which an element can follow.
        let mut headed = 0;
        while c < hi {
            if self.statement_start(c, 0) && self.flow_statement(c, hi) {
                return true;
            }
            c = match self.text(c) {
                "(" | "[" | "{" => {
                    let next = self.close_of(c).unwrap_or(c) + 1;
                    if c > 0
                        && matches!(self.text(c - 1), "if" | "while" | "for" | "with")
                        && !self.after_dot(c - 1)
                    {
                        headed = next;
                    }
                    next
                }
                // An element outside all brackets: from here on a line may be
                // its text, so what follows is no sign.
                "<" if c + 1 < hi
                    && self.glued(c + 1)
                    && (c == 0
                        || c == headed
                        || !matches!(self.text(c - 1), ")" | "]")
                            && (!self.is_ident(c - 1) || KEYWORDS.contains(&self.text(c - 1))))
                    && (self.is_ident(c + 1) || self.text(c + 1) == ">") =>
                {
                    match self.generic_arrow(c, hi) {
                        Some(paren) => paren,
                        None => return false,
                    }
                }
                _ => c + 1,
            };
        }
        false
    }

    /// The `(` of a generic arrow function or function type that starts with
    /// the `<` at `c`, `<T>(x: T): U => ...`. A JSX element is none: its text
    /// holds no `=>` outside `{...}`, and what follows it is seen by the `/`
    /// of its closing tag.
    fn generic_arrow(&self, c: usize, hi: usize) -> Option<usize> {
        let paren = self.angle_close(c, hi)? + 1;
        if !self.at(paren, hi, "(") {
            return None;
        }
        let mut end = self.close_of(paren).filter(|&p| p < hi)? + 1;
        if self.at(end, hi, ":") {
            let ty = end + 1;
            end = self.flow_type_end(ty, hi, true);
            // A bound, so that nested ones are not read again and again.
            if end > ty + 64 || (ty..end).any(|k| self.text(k).starts_with('/')) {
                return None;
            }
        }
        self.is_arrow(end, hi).then_some(paren)
    }

    /// Whether the import at `c` has a specifier `{type A}` or `{typeof A}`:
    /// two names in a row that are not `type as b`.
    fn imports_a_type(&self, c: usize, hi: usize) -> bool {
        let name = self.name_end(c + 1, hi);
        let open = if self.at(name, hi, ",") {
            name + 1
        } else {
            name
        };
        if !self.at(open, hi, "{") {
            return false;
        }
        let Some(close) = self.close_of(open).filter(|&p| p < hi) else {
            return false;
        };
        (open + 1..close - 1).any(|k| {
            matches!(self.text(k), "type" | "typeof")
                && matches!(self.text(k - 1), "{" | ",")
                && !self.glued(k + 1)
                && (self.text(k + 1) == "$" || self.is_ident(k + 1) && self.text(k + 1) != "as")
        })
    }

    /// Whether the statement at `c` is one only Flow has. Enough of it is
    /// asked for that a line of prose (JSX text) is not taken for one.
    fn flow_statement(&self, c: usize, hi: usize) -> bool {
        // The word at `k`, on the line of the one before it.
        let word = |k: usize| {
            if k < hi && self.is_ident(k) && self.same_line(k) {
                self.text(k)
            } else {
                ""
            }
        };
        // Whether the declaration word before `k` has a name, and `then`
        // (a `<` apart from the name would be a JSX tag).
        let named = |k: usize, then: &[&str]| {
            let end = self.name_end(k, hi);
            end > k
                && end < hi
                // `export default component in (a)` is about a value.
                && (end > k + 1 || !KEYWORDS.contains(&self.text(k)))
                && self.same_line(k)
                && then.contains(&self.text(end))
                && (self.text(end) != "<" || self.glued(end))
        };
        let declares = |k: usize| match word(k) {
            "type" => named(k + 1, &["=", "<"]),
            "opaque" => {
                word(k + 1) == "type" && named(k + 2, &["=", "<", ":", ";", "super", "extends"])
            }
            "interface" => named(k + 1, &["{", "<", "extends"]),
            "component" | "hook" => named(k + 1, &["(", "<"]),
            _ => false,
        };
        match self.text(c) {
            "import" if matches!(word(c + 1), "type" | "typeof") => {
                // `import type, {a} from` and `import type from` import a
                // value, also with `from` on the next line.
                if self.at(c + 2, hi, ",")
                    || self.at(c + 2, hi, "from") && !self.at(c + 3, hi, "from")
                {
                    return self.imports_a_type(c, hi);
                }
                // A few names and `{...}`, of any length, then `from 'm'`.
                let mut k = c + 2;
                for _ in 0..14 {
                    if k + 1 >= hi {
                        return false;
                    }
                    if self.text(k) == "from" && self.tok(k + 1).class == TokenClass::Literal {
                        return true;
                    }
                    k = match self.text(k) {
                        "{" => match self.close_of(k) {
                            Some(p) => p + 1,
                            None => return false,
                        },
                        "," | "*" | "$" => k + 1,
                        _ if self.is_ident(k) => k + 1,
                        _ => return false,
                    };
                }
                false
            }
            "import" => self.imports_a_type(c, hi),
            "export" => {
                declares(c + 1)
                    || word(c + 1) == "default"
                        && matches!(word(c + 2), "component" | "hook")
                        && declares(c + 2)
                    || word(c + 1) == "declare" && self.flow_statement(c + 1, hi)
                    || word(c + 1) == "type" && (self.at(c + 2, hi, "{") || self.at(c + 2, hi, "*"))
            }
            "declare" => match word(c + 1) {
                "class" => named(c + 2, &["{", "<", "extends", "mixins", "implements"]),
                "function" => named(c + 2, &["(", "<"]),
                "var" | "let" | "const" => named(c + 2, &[":", ";"]),
                "enum" | "namespace" => named(c + 2, &["{"]),
                "module" => {
                    c + 3 < hi
                        && (self.text(c + 3) == "{"
                            || self.text(c + 2) == "." && self.text(c + 3) == "exports")
                }
                "export" if self.at(c + 2, hi, "*") || self.at(c + 2, hi, "{") => true,
                "export" => matches!(
                    word(c + 2),
                    "default"
                        | "class"
                        | "function"
                        | "var"
                        | "let"
                        | "const"
                        | "type"
                        | "opaque"
                        | "interface"
                        | "component"
                        | "hook"
                ),
                _ => declares(c + 1),
            },
            _ => false,
        }
    }

    /// Whether a class member can start at `c`: first in its body `lo..`,
    /// after `;` or `}` (in a `declare class` also `,`), after `@@` or a
    /// decorator of one word, or on a new line after the end of an expression
    /// or type.
    pub(super) fn member_start(&self, c: usize, lo: usize, declared: bool) -> bool {
        if c == lo {
            return true;
        }
        let prev = self.text(c - 1);
        let before = |text: &str| c >= lo + 2 && self.text(c - 2) == text;
        matches!(prev, ";" | "}")
            || declared && prev == ","
            || before("@")
            || !self.same_line(c)
                && (matches!(prev, ")" | "]")
                    // The end of a type, not of a `=>`.
                    || prev == ">" && !(c > 1 && self.is_arrow(c - 2, c))
                    // The type `*`, not a product.
                    || prev == "*" && [":", "|", "&", "?"].into_iter().any(before)
                    // `x = a++`.
                    || matches!(prev, "+" | "-") && before(prev) && self.glued(c - 1)
                    || matches!(
                        self.tok(c - 1).class,
                        TokenClass::Identifier | TokenClass::Literal
                    ))
    }

    /// Whether code token `c` starts on the line the one before it ends on.
    pub(super) fn same_line(&self, c: usize) -> bool {
        c > 0 && c < self.code.len() && self.tok(c).span.start_line == self.tok(c - 1).span.end_line
    }

    /// Whether code token `c` touches the one before it.
    pub(super) fn glued(&self, c: usize) -> bool {
        c > 0 && self.tok(c).span.start == self.tok(c - 1).span.end
    }

    /// Whether Flow's `declare` is among the prefixes `start..kw`.
    pub(super) fn declared(&self, start: usize, kw: usize) -> bool {
        self.flow && (start..kw).any(|c| self.text(c) == "declare")
    }

    /// Whether a statement can start at `c`: first in its range or on its
    /// line, or after `;`, `{` or `}`.
    fn statement_start(&self, c: usize, lo: usize) -> bool {
        c == lo || !self.same_line(c) || matches!(self.text(c - 1), ";" | "{" | "}")
    }

    /// End of the name at `c`: words and `$` with nothing between them, which
    /// the tokenizer splits (`React$Node`, `$ReadOnly`). `c` if none is there.
    pub(super) fn name_end(&self, c: usize, hi: usize) -> usize {
        let part = |k: usize| self.is_ident(k) || self.text(k) == "$";
        let mut end = c;
        while end < hi && part(end) && (end == c || self.glued(end)) {
            end += 1;
        }
        end
    }

    /// A declaration only Flow has, at its keyword `kw`; returns where to go
    /// on. `lo` is where the range starts, `first` where the declaration can.
    pub(super) fn flow_declaration(
        &self,
        kw: usize,
        (lo, first): (usize, usize),
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let word = self.text(kw);
        if !matches!(
            word,
            "type" | "opaque" | "interface" | "component" | "hook" | "module" | "namespace"
        ) || kw + 2 >= hi
            || !self.same_line(kw + 1)
            // `type$a` is a name.
            || self.glued(kw + 1)
            || KEYWORDS.contains(&self.text(kw + 1))
        {
            return None;
        }
        let start = self.start_of(kw, first);
        if !self.statement_start(start, lo) {
            return None;
        }
        let declared = self.declared(start, kw);
        match word {
            "type" => self.flow_alias(kw + 1, start, false, hi, out),
            "opaque" if self.text(kw + 1) == "type" && self.same_line(kw + 2) => {
                self.flow_alias(kw + 2, start, true, hi, out)
            }
            "interface" => {
                let end = self.name_end(kw + 1, hi);
                if end == kw + 1 || end >= hi || !matches!(self.text(end), "{" | "<" | "extends") {
                    return None;
                }
                // A `<` on the next line is a tag after JSX text.
                if self.text(end) == "<" && !self.same_line(end) {
                    return None;
                }
                let open = self.body_brace(end, hi)?;
                let close = self.close_of(open).filter(|&p| p < hi)?;
                self.push_type(out, (kw + 1, end), "interface", (start, close));
                Some(close + 1)
            }
            "component" | "hook" => {
                // The whole of `$Name`, `Name$Part`.
                let name = (kw + 1, self.name_end(kw + 1, hi));
                // Flow requires these names.
                let named = if word == "hook" {
                    self.text(name.0).starts_with("use")
                } else {
                    !self.text(name.0).starts_with(|c: char| c.is_lowercase())
                };
                if name.1 == name.0 || !named {
                    return None;
                }
                let mut paren = name.1;
                if self.at(paren, hi, "<") && self.same_line(paren) {
                    paren = self.angle_close(paren, hi)? + 1;
                }
                if !self.at(paren, hi, "(") {
                    return None;
                }
                let mut end = self.close_of(paren).filter(|&p| p < hi)? + 1;
                if word == "hook" && self.at(end, hi, ":") {
                    end = self.return_type_end(end, hi, false);
                } else if word == "component" && self.at(end, hi, "renders") {
                    end = self.flow_type_end(end, hi, false);
                }
                if declared && !self.at(end, hi, "{") {
                    return self.signature(name, word, start, end, hi, out);
                }
                if !self.at(end, hi, "{") {
                    return None;
                }
                let close = self.close_of(end).filter(|&p| p < hi)?;
                self.push_named(out, name, SymbolKind::Function, word, (start, close));
                Some(end + 1)
            }
            "module" | "namespace"
                if declared
                    && self.text(kw + 2) == "{"
                    && (word == "module" || self.is_ident(kw + 1)) =>
            {
                let name = self.tok(kw + 1);
                let text = match name.class {
                    TokenClass::Identifier => name.text.as_str(),
                    _ => name.text.trim_matches(['"', '\'']),
                };
                let close = self.close_of(kw + 2).filter(|&p| p < hi)?;
                if text.is_empty() {
                    return None;
                }
                out.push(SymbolDecl {
                    owner: None,
                    name: text.to_string(),
                    kind: SymbolKind::Module,
                    lang_kind: Some(word.into()),
                    span: span_between(&self.tok(start).span, &self.tok(close).span),
                });
                Some(kw + 3)
            }
            _ => None,
        }
    }

    /// Pushes a type whose name is code tokens `name.0..name.1`.
    pub(super) fn push_type(
        &self,
        out: &mut Vec<SymbolDecl>,
        name: (usize, usize),
        lang: &str,
        span: (usize, usize),
    ) {
        self.push_named(out, name, SymbolKind::Type, lang, span);
    }

    /// Pushes a symbol whose name is code tokens `name.0..name.1`.
    fn push_named(
        &self,
        out: &mut Vec<SymbolDecl>,
        name: (usize, usize),
        kind: SymbolKind,
        lang: &str,
        span: (usize, usize),
    ) {
        out.push(SymbolDecl {
            owner: None,
            name: (name.0..name.1).map(|c| self.text(c)).collect(),
            kind,
            lang_kind: Some(lang.into()),
            span: span_between(&self.tok(span.0).span, &self.tok(span.1).span),
        });
    }

    /// `[opaque] type Name<T> [: Super] [= Type][;]`, from the name.
    fn flow_alias(
        &self,
        name: usize,
        start: usize,
        opaque: bool,
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let name_end = self.name_end(name, hi);
        if name_end == name {
            return None;
        }
        let mut c = name_end;
        if self.at(c, hi, "<") {
            c = self.angle_close(c, hi)? + 1;
        }
        // `: Super`, or `super Lower extends Upper`.
        while opaque && [":", "super", "extends"].iter().any(|w| self.at(c, hi, w)) {
            let end = self.flow_type_end(c + 1, hi, false);
            if end == c + 1 {
                break;
            }
            c = end;
        }
        if self.at(c, hi, "=") && !self.is_arrow(c, hi) {
            let end = self.flow_type_end(c + 1, hi, false);
            if end == c + 1 {
                return None;
            }
            c = end;
        } else if !opaque {
            return None;
        }
        let last = if self.at(c, hi, ";") { c } else { c - 1 };
        let lang = if opaque { "opaque_type" } else { "type" };
        self.push_type(out, (name, name_end), lang, (start, last));
        Some(last + 1)
    }

    /// A `declare`d function without a body, whose header ends before `end`.
    pub(super) fn signature(
        &self,
        name: (usize, usize),
        lang: &str,
        start: usize,
        end: usize,
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let last = if self.at(end, hi, ";") { end } else { end - 1 };
        self.push_named(out, name, SymbolKind::Function, lang, (start, last));
        Some(last + 1)
    }

    /// A method with type parameters or a return type, `name<T>(...): T {`,
    /// or in a `declare class` its signature; `at` is where the member starts
    /// and its name. Returns where to go on.
    pub(super) fn flow_method(
        &self,
        at: (usize, usize),
        lang: &str,
        hi: usize,
        declared: bool,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let (start, name) = at;
        if name + 1 >= hi {
            return None;
        }
        let mut paren = name + 1;
        if self.text(paren) == "<" {
            paren = self.angle_close(paren, hi)? + 1;
        }
        if !self.at(paren, hi, "(") {
            return None;
        }
        let params = self.close_of(paren).filter(|&p| p < hi)?;
        let mut end = params + 1;
        if self.at(end, hi, ":") {
            end = self.return_type_end(end, hi, false);
            if end == params + 2 {
                return None;
            }
        }
        let lang = if self.text(name) == "constructor" {
            "constructor"
        } else {
            lang
        };
        if self.at(end, hi, "{") {
            let close = self.close_of(end).filter(|&p| p < hi)?;
            self.push(out, name, SymbolKind::Method, lang, (start, close));
            self.scan(end + 1, close, out);
            return Some(close + 1);
        }
        if !declared || end == params + 1 {
            return None;
        }
        let last = if self.at(end, hi, ";") { end } else { end - 1 };
        self.push(out, name, SymbolKind::Method, lang, (start, last));
        Some(last + 1)
    }

    /// Past a `%checks` or `%checks(...)` predicate at `c`, if one is there.
    pub(super) fn checks_end(&self, c: usize, hi: usize) -> usize {
        if !self.at(c, hi, "%") || !self.at(c + 1, hi, "checks") {
            return c;
        }
        if self.at(c + 2, hi, "(") {
            if let Some(p) = self.close_of(c + 2).filter(|&p| p < hi) {
                return p + 1;
            }
        }
        c + 2
    }

    /// Code position just past the Flow type at `c`: the first token that
    /// cannot continue it, or `hi`; `c` when no type starts there. `arrow`:
    /// the return type of an arrow function, whose own `=>` ends it.
    ///
    /// Where a type goes on depends only on the position and on whether an
    /// operand is expected, so a long scan is remembered for every step of it.
    pub(super) fn flow_type_end(&self, start: usize, hi: usize, arrow: bool) -> usize {
        let mut visited = Vec::new();
        let (mut c, mut operand) = (start, true);
        let end = loop {
            let known = &self.memos.flow_types;
            if let Some(&end) = known
                .borrow()
                .get(&(c, hi, operand, arrow))
                .filter(|_| memo_on())
            {
                break end;
            }
            visited.push((c, hi, operand, arrow));
            match self.flow_type_step(c, hi, operand, arrow) {
                Some(next) => (c, operand) = next,
                None => break c,
            }
        };
        // Short types are cheaper to read again.
        if visited.len() > if cfg!(test) { 3 } else { 32 } {
            let mut known = self.memos.flow_types.borrow_mut();
            known.extend(visited.into_iter().map(|at| (at, end)));
        }
        end
    }

    /// One step of [`Scanner::flow_type_end`]: the next position and whether
    /// an operand is expected there, or `None` where the type ends.
    fn flow_type_step(
        &self,
        c: usize,
        hi: usize,
        operand: bool,
        arrow: bool,
    ) -> Option<(usize, bool)> {
        if c >= hi {
            return None;
        }
        if self.is_arrow(c, hi) {
            // `(A, B) => C`, or `A => C` without parentheses.
            return (!operand && !arrow).then_some((c + 2, true));
        }
        let t = self.text(c);
        match t {
            "{" | "(" | "[" => {
                // `T[]` and `T['key']` go on, on the same line.
                if !operand && (t != "[" || !self.same_line(c)) {
                    return None;
                }
                let p = self.close_of(c).filter(|&p| p < hi)?;
                Some((p + 1, false))
            }
            // `A<T>` ends an operand, `<T>(x: T) => T` starts one.
            "<" => Some((self.angle_close(c, hi)? + 1, operand)),
            "|" | "&" | "?" | ":" | "." | "-" | "+" => Some((c + 1, true)),
            // The existential type.
            "*" if operand => Some((c + 1, false)),
            "class" | "function" | "enum" => None,
            // An inline `interface [extends A] {...}`, whose body is the
            // operand, or the next declaration.
            "interface" => {
                let inline = operand && c + 1 < hi && matches!(self.text(c + 1), "{" | "extends");
                let open = self.body_brace(c + 1, hi).filter(|_| inline)?;
                Some((open, operand))
            }
            // `import('m').T`, `new (a: T) => U`: TypeScript, but seen in
            // Flow files too; the group after the word is the operand.
            "import" if operand && self.at(c + 1, hi, "(") => Some((c + 1, true)),
            "new" if operand && (self.at(c + 1, hi, "(") || self.at(c + 1, hi, "<")) => {
                Some((c + 1, true))
            }
            _ if self.tok(c).class == TokenClass::Literal => operand.then_some((c + 1, false)),
            _ if t == "$" || self.is_ident(c) => {
                // `renders? T`, `renders* T`.
                let star = t == "renders" && c + 1 < hi && matches!(self.text(c + 1), "?" | "*");
                let next = c + 1 + usize::from(star);
                if operand && self.is_type_prefix(c, hi) {
                    Some((next, true))
                } else if operand && !self.starts_statement(c, hi) {
                    Some((self.name_end(c, hi), false))
                } else if !operand && INFIX_WORDS.contains(&t) && self.same_line(c) {
                    // `component(...) renders T` too.
                    Some((next, true))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Whether the word at `c` belongs to the type operand after it, rather
    /// than being a type's name.
    fn is_type_prefix(&self, c: usize, hi: usize) -> bool {
        if c + 1 >= hi {
            return false;
        }
        let next = self.text(c + 1);
        // `component(...) renders T`, `hook (x) => T`.
        if matches!(self.text(c), "component" | "hook") {
            // `component<T>(...)` too.
            return next == "("
                || next == "<"
                    && self
                        .angle_close(c + 1, hi)
                        .is_some_and(|p| self.at(p + 1, hi, "(") && self.same_line(p + 1));
        }
        // `keyof {...}`, `renders {}`: neither names a type a body follows.
        if next == "{" && matches!(self.text(c), "keyof" | "renders") && self.same_line(c + 1) {
            return true;
        }
        // `typeof is` is about a value, whatever its name.
        let infix = INFIX_WORDS.contains(&next) && self.text(c) != "typeof";
        PREFIX_WORDS.contains(&self.text(c))
            && (self.is_ident(c + 1) && !infix
                || self.tok(c + 1).class == TokenClass::Literal
                || matches!(next, "(" | "[" | "$" | "?" | "*"))
            && self.same_line(c + 1)
    }
}
