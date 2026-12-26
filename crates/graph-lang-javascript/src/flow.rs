//! Flow, the type syntax of `.js` files (#470): JavaScript mode only.
//!
//! Everything here is tried where plain JavaScript has a syntax error (a `:`
//! after a parameter list, two names in a row on one line, ...), so files
//! without Flow scan as before and no `@flow` marker is needed. The words
//! `type`, `opaque`, `interface`, `component`, `hook` and `declare` stay
//! plain identifiers everywhere else.
use super::Scanner;
use graph_core::scan::span_between;
use graph_core::{SymbolDecl, SymbolKind, TokenClass};

/// Words before a type operand (`typeof x`, `(x) => implies x is T`).
const PREFIX_WORDS: &[&str] = &[
    "keyof", "typeof", "infer", "readonly", "renders", "implies", "asserts",
];
/// Words between two type operands (`x is T`, `A extends B ? C : D`).
const INFIX_WORDS: &[&str] = &["is", "extends", "renders", "in", "as"];

impl Scanner<'_> {
    /// Whether code token `c` starts on the line the one before it ends on.
    fn same_line(&self, c: usize) -> bool {
        c > 0 && self.tok(c).span.start_line == self.tok(c - 1).span.end_line
    }

    /// Whether code token `c` touches the one before it.
    fn glued(&self, c: usize) -> bool {
        c > 0 && self.tok(c).span.start == self.tok(c - 1).span.end
    }

    /// Whether `c` is Flow's `declare` in front of the declaration word `next`.
    pub(super) fn flow_declare(&self, c: usize, next: usize) -> bool {
        !self.ts && self.text(c) == "declare" && self.same_line(next)
    }

    /// Whether Flow's `declare` is among the prefixes `start..kw`.
    pub(super) fn declared(&self, start: usize, kw: usize) -> bool {
        !self.ts && (start..kw).any(|c| self.text(c) == "declare")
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
    /// on.
    pub(super) fn flow_declaration(
        &self,
        kw: usize,
        lo: usize,
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let word = self.text(kw);
        if !matches!(
            word,
            "type" | "opaque" | "interface" | "component" | "hook" | "module"
        ) || kw + 2 >= hi
            || !self.same_line(kw + 1)
        {
            return None;
        }
        let start = self.start_of(kw, lo);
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
                if end == kw + 1 {
                    return None;
                }
                let open = self.body_brace(end, hi)?;
                let close = self.close_of(open).filter(|&p| p < hi)?;
                self.push_type(out, (kw + 1, end), "interface", (start, close));
                Some(close + 1)
            }
            "component" | "hook" => {
                let name = kw + 1;
                if !self.is_ident(name) {
                    return None;
                }
                let mut paren = name + 1;
                if self.text(paren) == "<" {
                    paren = self.angle_close(paren, hi)? + 1;
                }
                if paren >= hi || self.text(paren) != "(" {
                    return None;
                }
                let mut end = self.close_of(paren).filter(|&p| p < hi)? + 1;
                if end < hi && word == "hook" && self.text(end) == ":" {
                    end = self.return_type_end(end, hi, false);
                } else if end < hi && word == "component" && self.text(end) == "renders" {
                    end = self.flow_type_end(end, hi, false);
                }
                if declared && !(end < hi && self.text(end) == "{") {
                    return self.signature(name, word, start, end, hi, out);
                }
                if end >= hi || self.text(end) != "{" {
                    return None;
                }
                let close = self.close_of(end).filter(|&p| p < hi)?;
                self.push(out, name, SymbolKind::Function, word, (start, close));
                Some(end + 1)
            }
            "module" if declared && self.text(kw + 2) == "{" => {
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
                    lang_kind: Some("module".into()),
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
        out.push(SymbolDecl {
            owner: None,
            name: (name.0..name.1).map(|c| self.text(c)).collect(),
            kind: SymbolKind::Type,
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
        if c < hi && self.text(c) == "<" {
            c = self.angle_close(c, hi)? + 1;
        }
        if opaque && c < hi && self.text(c) == ":" {
            c = self.flow_type_end(c + 1, hi, false);
        }
        if c < hi && self.text(c) == "=" && !self.is_arrow(c, hi) {
            let end = self.flow_type_end(c + 1, hi, false);
            if end == c + 1 {
                return None;
            }
            c = end;
        } else if !opaque {
            return None;
        }
        let last = if c < hi && self.text(c) == ";" {
            c
        } else {
            c - 1
        };
        let lang = if opaque { "opaque_type" } else { "type" };
        self.push_type(out, (name, name_end), lang, (start, last));
        Some(last + 1)
    }

    /// A `declare`d function without a body, whose header ends before `end`.
    pub(super) fn signature(
        &self,
        name: usize,
        lang: &str,
        start: usize,
        end: usize,
        hi: usize,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let last = if end < hi && self.text(end) == ";" {
            end
        } else {
            end - 1
        };
        self.push(out, name, SymbolKind::Function, lang, (start, last));
        Some(last + 1)
    }

    /// A method with type parameters or a return type, `name<T>(...): T {`,
    /// or in a `declare class` its signature; `at` is where the member starts
    /// and its name. Returns where to go on: past the annotation when it is no
    /// method after all (`x = a ? f(b) : c`), so no token is read twice.
    pub(super) fn flow_method(
        &self,
        at: (usize, usize),
        lang: &str,
        hi: usize,
        declared: bool,
        out: &mut Vec<SymbolDecl>,
    ) -> Option<usize> {
        let (start, name) = at;
        // `x = function (a): T {}` is a field.
        if name + 1 >= hi || self.text(name) == "function" {
            return None;
        }
        let mut paren = name + 1;
        if self.text(paren) == "<" {
            paren = self.angle_close(paren, hi)? + 1;
        }
        if paren >= hi || self.text(paren) != "(" {
            return None;
        }
        let params = self.close_of(paren).filter(|&p| p < hi)?;
        let mut end = params + 1;
        if end < hi && self.text(end) == ":" {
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
        if end < hi && self.text(end) == "{" {
            let close = self.close_of(end).filter(|&p| p < hi)?;
            self.push(out, name, SymbolKind::Method, lang, (start, close));
            self.scan(end + 1, close, out);
            return Some(close + 1);
        }
        if declared && end > params + 1 {
            let last = if end < hi && self.text(end) == ";" {
                end
            } else {
                end - 1
            };
            self.push(out, name, SymbolKind::Method, lang, (start, last));
            return Some(last + 1);
        }
        (end > params + 1).then_some(end)
    }

    /// Past a `%checks` or `%checks(...)` predicate at `c`, if one is there.
    pub(super) fn checks_end(&self, c: usize, hi: usize) -> usize {
        if c + 1 >= hi || self.text(c) != "%" || self.text(c + 1) != "checks" {
            return c;
        }
        if c + 2 < hi && self.text(c + 2) == "(" {
            if let Some(p) = self.close_of(c + 2).filter(|&p| p < hi) {
                return p + 1;
            }
        }
        c + 2
    }

    /// Code position just past the Flow type at `c`: the first token that
    /// cannot continue it, or `hi`; `c` when no type starts there. `arrow`:
    /// the return type of an arrow function, whose own `=>` ends it.
    pub(super) fn flow_type_end(&self, mut c: usize, hi: usize, arrow: bool) -> usize {
        // Whether an operand is expected.
        let mut operand = true;
        while c < hi {
            if self.is_arrow(c, hi) {
                // `(A, B) => C`, or `A => C` without parentheses.
                if operand || arrow {
                    return c;
                }
                c += 2;
                operand = true;
                continue;
            }
            let t = self.text(c);
            match t {
                "{" | "(" | "[" => {
                    // `T[]` and `T['key']` go on, on the same line.
                    if !operand && (t != "[" || !self.same_line(c)) {
                        return c;
                    }
                    let Some(p) = self.close_of(c).filter(|&p| p < hi) else {
                        return c;
                    };
                    c = p + 1;
                    operand = false;
                }
                // `A<T>` ends an operand, `<T>(x: T) => T` starts one.
                "<" => match self.angle_close(c, hi) {
                    Some(p) => c = p + 1,
                    None => return c,
                },
                "|" | "&" | "?" | ":" | "." | "-" | "+" => {
                    c += 1;
                    operand = true;
                }
                // The existential type.
                "*" if operand => {
                    c += 1;
                    operand = false;
                }
                "class" | "function" | "enum" => return c,
                // An inline `interface [extends A] {...}`, whose body is the
                // operand, or the next declaration.
                "interface" => {
                    let inline =
                        operand && c + 1 < hi && matches!(self.text(c + 1), "{" | "extends");
                    match self.body_brace(c + 1, hi).filter(|_| inline) {
                        Some(open) => c = open,
                        None => return c,
                    }
                }
                _ if self.tok(c).class == TokenClass::Literal => {
                    if !operand {
                        return c;
                    }
                    c += 1;
                    operand = false;
                }
                _ if t == "$" || self.is_ident(c) => {
                    if operand && self.is_type_prefix(c, hi) {
                        // `renders? T`, `renders* T`.
                        let star = t == "renders" && matches!(self.text(c + 1), "?" | "*");
                        c += 1 + usize::from(star);
                    } else if operand && !self.starts_statement(c, hi) {
                        c = self.name_end(c, hi);
                        operand = false;
                    } else if !operand && INFIX_WORDS.contains(&t) && self.same_line(c) {
                        // `component(...) renders T` too.
                        let star =
                            t == "renders" && c + 1 < hi && matches!(self.text(c + 1), "?" | "*");
                        c += 1 + usize::from(star);
                        operand = true;
                    } else {
                        return c;
                    }
                }
                _ => return c,
            }
        }
        c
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
            return next == "(";
        }
        PREFIX_WORDS.contains(&self.text(c))
            && (self.is_ident(c + 1) && !INFIX_WORDS.contains(&next)
                || self.tok(c + 1).class == TokenClass::Literal
                || matches!(next, "(" | "[" | "$" | "?" | "*"))
            && self.same_line(c + 1)
    }
}
