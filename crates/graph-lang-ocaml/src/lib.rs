//! OCaml extractor (`.ml`, `.mli`): a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer, except comments, strings,
//! characters and numbers, which [`lex`] finds first. [`items`] splits a file
//! into its structure and signature items, and this module reads what each
//! one declares:
//!
//! | OCaml | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `module M = ...` / `module M : ...` | Module | `module` |
//! | `module F (X : S) = ...` / `module F = functor ...` | Module | `functor` |
//! | `module type S = ...` | Module | `module_type` |
//! | `let f x = ...`, `let f = fun ...`, `let f = function ...` | Function | `let` |
//! | any other `let x = ...`, each name of `let a, b = ...` | Variable | `let` |
//! | `let%test "name" = ...`, any extension whose pattern is a string | Function | `test` |
//! | `type t = ...` | Type | `type` |
//! | `type t += ...` | Type | `type_extension` |
//! | a constructor of a type, also `[]`, `()`, `(::)`, `true` and `false` | Constant | `constructor` |
//! | a field of a record, also one in a constructor | Variable | `field` |
//! | `exception E ...` | Type | `exception` |
//! | `external f : ...` | Function | `external` |
//! | `val f : a -> b` / `val x : t` in a signature, `val x = ...` in a class | Function / Variable | `val` |
//! | `class c = ...` / `class type c = ...` | Type | `class` / `class_type` |
//! | `method m = ...` / `method m : ...` | Method | `method` |
//!
//! Each `and` declares a symbol of its own, which starts at the `and`. A
//! declaration spans from its keyword to the end of its item, attributes
//! after it included (`[@@deriving show]`, for a field also one after its
//! `;`); a comment before it is not part
//! of it. An operator is named without its parentheses (`let ( + ) a b` is
//! `+`), `type M.t += A` is `t`, a raw identifier (`\#type`) is `type`.
//!
//! Items are found in the file and in every `struct` and `sig` of a module,
//! module type, `include` or `open` item, also an argument
//! (`Map.Make (struct ... end)`); the body of a `let`, a method or a class
//! item is not scanned, so there are no local declarations, and neither is
//! `let x = 1 in ...` one at the top level. `let () = ...`, `let _ = ...` and
//! patterns other than names and tuples of names declare nothing, nor does
//! what is nested in more than 64 modules.
//!
//! An unterminated string or comment sets `has_errors`, and the file then
//! gets tokens only. Brackets and blocks that do not match only cost the
//! items they stand in.
//!
//! Known limits: the names in record, constructor and annotated tuple
//! patterns and after `as`, the tags of polymorphic variants, the methods of object types,
//! and what a preprocessor or an extension node makes (`[@@deriving]`,
//! `[%%import]`, camlp4 quotations) are not symbols. All branches of a cppo
//! `#if` are read, its directives are not, nor are line directives (`# 1
//! "a.mly"`). A quoted string whose identifier has a capital letter
//! (`{Id|...|Id}`), an error in OCaml, is read as code and not flagged;
//! one that spells it with composed letters before and decomposed ones after
//! the text is flagged as unterminated, and so is a camlp4 or camlp5
//! quotation that holds an odd `"` or a `(*`.
use graph_core::scan::{code_index, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass};

mod items;
pub mod lex;

use items::{Decl, Items, What};

pub struct OcamlExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// a name may hold primes, `//` and `/*` are not comments.
pub const OCAML_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    prime_idents: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "module",
    "functor",
    "module_type",
    "let",
    "test",
    "type",
    "type_extension",
    "constructor",
    "field",
    "exception",
    "external",
    "val",
    "class",
    "class_type",
    "method",
];

/// Longest name of a test, in characters.
const MAX_NAME: usize = 256;

impl Extractor for OcamlExtractor {
    fn language(&self) -> &str {
        "ocaml"
    }

    fn extensions(&self) -> &[&str] {
        &["ml", "mli"]
    }

    fn version(&self) -> String {
        format!("ocaml-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let code = code_index(&tokens, &[TokenClass::Comment]);
        let code = items::without_directives(&tokens, code);
        let items = Items::new(code.iter().map(|&i| &tokens[i]).collect());
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(items.clone())
        };
        let keywords: Vec<usize> = code
            .iter()
            .zip(&items.keyword)
            .filter_map(|(&i, &k)| k.then_some(i))
            .collect();
        for i in keywords {
            tokens[i].class = TokenClass::Keyword;
        }
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// The symbols of a file.
fn symbols(mut items: Items) -> Vec<SymbolDecl> {
    let decls = items.scan();
    let mut s = Scanner {
        t: items,
        out: Vec::new(),
    };
    for d in &decls {
        s.declaration(d);
    }
    s.out
        .sort_by_key(|s| (s.span.start, std::cmp::Reverse(s.span.end)));
    s.out
}

struct Scanner<'a> {
    t: Items<'a>,
    out: Vec<SymbolDecl>,
}

impl Scanner<'_> {
    fn text(&self, c: usize) -> &str {
        self.t.text(c)
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang_kind: &str, first: usize, last: usize) {
        // `\#type` is the name `type`.
        let name = match name.strip_prefix("\\#") {
            Some(raw) => raw.to_string(),
            None => name,
        };
        self.out.push(SymbolDecl::new(
            name,
            kind,
            Some(lang_kind.to_string()),
            span_between(&self.t.toks[first].span, &self.t.toks[last].span),
        ));
    }

    /// The position after the bracket at `c`, or after `c`.
    fn past(&self, c: usize) -> usize {
        self.t.closes[c].unwrap_or(c) + 1
    }

    /// Whether an attribute (`[@inline]`, `[@@deriving show]`) is at `c`.
    fn attribute(&self, c: usize) -> bool {
        self.text(c) == "[" && self.text(c + 1) == "@" && self.t.adjacent(c, c + 1)
    }

    /// The position after the attributes and the words of `skip` at `c`.
    fn skip(&self, mut c: usize, skip: &[&str]) -> usize {
        while self.attribute(c) || skip.contains(&self.text(c)) {
            c = self.past(c);
        }
        c
    }

    /// Whether a name that is no reserved word is at `c`.
    fn is_name(&self, c: usize) -> bool {
        self.t.toks.get(c).is_some_and(|t| {
            t.class == TokenClass::Identifier && !self.t.keyword[c] && t.text != "_"
        })
    }

    /// Whether a name with a capital letter is at `c`.
    fn is_capital(&self, c: usize) -> bool {
        self.is_name(c) && self.text(c).starts_with(char::is_uppercase)
    }

    /// The lower-case name or the operator in parentheses at `c`, and the
    /// position after it.
    fn value_name(&self, c: usize) -> Option<(String, usize)> {
        if self.is_name(c) && !self.is_capital(c) {
            return Some((self.text(c).to_string(), c + 1));
        }
        if self.text(c) != "(" {
            return None;
        }
        // No operator is longer than a few tokens (`.%{;..}<-`).
        let close = self.t.closes[c].filter(|&x| x > c + 1 && x < c + 24)?;
        let inner = c + 1..close;
        let word = &self.t.toks[c + 1];
        let operator = if word.class == TokenClass::Identifier {
            // `(mod)`, `( let* )`, `( and+ )`
            matches!(
                word.text.as_str(),
                "asr" | "land" | "lor" | "lsl" | "lsr" | "lxor" | "mod" | "or"
            ) && close == c + 2
                || matches!(word.text.as_str(), "let" | "and")
                    && close > c + 2
                    && self.symbolic(c + 2..close)
        } else {
            self.symbolic(inner.clone())
        };
        let name: String = inner.map(|k| self.text(k)).collect();
        operator.then_some((name, close + 1))
    }

    /// Whether the tokens in `range` are characters of an operator.
    fn symbolic(&self, mut range: std::ops::Range<usize>) -> bool {
        range.all(|k| {
            let t = self.t.toks[k];
            matches!(t.class, TokenClass::Operator | TokenClass::Punctuation)
                && !matches!(t.text.as_str(), "'" | "`" | "," | ";;")
        })
    }

    /// The first position in `[c, hi)` outside brackets where `found` holds.
    fn find(&self, mut c: usize, hi: usize, found: impl Fn(&Self, usize) -> bool) -> Option<usize> {
        while c < hi {
            if found(self, c) {
                return Some(c);
            }
            c = self.past(c);
        }
        None
    }

    fn arrow(&self, c: usize) -> bool {
        self.text(c) == "-" && self.text(c + 1) == ">" && self.t.adjacent(c, c + 1)
    }

    /// Whether the `<` of an object type (`< m : int >`) is at `c`, not that
    /// of a preprocessor's version test (`##V<5##`).
    fn opens_object(&self, c: usize) -> bool {
        let next = self.t.toks.get(c + 1);
        self.text(c) == "<" && next.is_some_and(|t| t.class != TokenClass::Literal)
    }

    /// Whether the type in `[c, hi)` is that of a function: it has an arrow
    /// outside brackets and object types (`< m : a -> b >`).
    fn is_arrow_type(&self, mut c: usize, hi: usize) -> bool {
        let mut objects = 0usize;
        while c < hi {
            if self.arrow(c) {
                if objects == 0 {
                    return true;
                }
                c += 1;
            } else if self.opens_object(c) {
                objects += 1;
            } else if self.text(c) == ">" {
                objects = objects.saturating_sub(1);
            }
            c = self.past(c);
        }
        false
    }

    fn declaration(&mut self, d: &Decl) {
        let (first, last) = (d.first, d.last);
        // After the keyword and its extension (`let%expect_test`).
        let c = self.skip(d.name, &[]);
        if c > last {
            return;
        }
        match d.what {
            What::Let => self.binding(d, self.skip(c, &["rec"])),
            What::Module | What::ModuleType => {
                let c = self.skip(c, &["rec"]);
                if !self.is_name(c) || c > last {
                    return;
                }
                let next = self.skip(c + 1, &[]);
                let functor = self.text(next) == "("
                    || (matches!(self.text(next), "=" | ":") && self.text(next + 1) == "functor");
                let lang_kind = match d.what {
                    What::ModuleType => "module_type",
                    _ if functor && next < last => "functor",
                    _ => "module",
                };
                self.push(
                    self.text(c).to_string(),
                    SymbolKind::Module,
                    lang_kind,
                    first,
                    last,
                );
            }
            What::Type => self.type_(d, self.skip(c, &["nonrec"])),
            What::Exception => {
                if self.is_capital(c) {
                    let name = self.text(c).to_string();
                    self.push(name, SymbolKind::Type, "exception", first, last);
                    self.inline_record(c, last + 1);
                }
            }
            What::External | What::Val => {
                let Some((name, next)) = self.value_name(c) else {
                    return;
                };
                let (kind, lang_kind) = if d.what == What::External {
                    (SymbolKind::Function, "external")
                } else if self.is_arrow_type(next, last) {
                    (SymbolKind::Function, "val")
                } else {
                    (SymbolKind::Variable, "val")
                };
                self.push(name, kind, lang_kind, first, last);
            }
            What::Class | What::ClassType => {
                let mut c = self.skip(c, &["virtual"]);
                if self.text(c) == "[" {
                    c = self.past(c);
                }
                if self.is_name(c) && c <= last {
                    let lang_kind = if d.what == What::Class {
                        "class"
                    } else {
                        "class_type"
                    };
                    self.push(
                        self.text(c).to_string(),
                        SymbolKind::Type,
                        lang_kind,
                        first,
                        last,
                    );
                }
            }
            What::Method | What::ObjectVal => {
                let c = self.skip(c, &["!", "private", "virtual", "mutable"]);
                if self.is_name(c) && c <= last {
                    let (kind, lang_kind) = if d.what == What::Method {
                        (SymbolKind::Method, "method")
                    } else {
                        (SymbolKind::Variable, "val")
                    };
                    self.push(self.text(c).to_string(), kind, lang_kind, first, last);
                }
            }
        }
    }

    /// The `let` or `and` whose pattern is at `c`.
    fn binding(&mut self, d: &Decl, c: usize) {
        let (first, last) = (d.first, d.last);
        if c > last {
            return;
        }
        let t = self.t.toks[c];
        if d.extension && t.class == TokenClass::Literal {
            // `let%expect_test "name" = ...`
            let name = t.text.trim_matches(|c| matches!(c, '"' | '{' | '|' | '}'));
            let name: Vec<&str> = name.split_whitespace().collect();
            let name: String = name.join(" ").chars().take(MAX_NAME).collect();
            let name = name.trim();
            if !name.is_empty()
                && !t
                    .text
                    .starts_with(|c: char| c == '\'' || c.is_ascii_digit())
            {
                self.push(name.to_string(), SymbolKind::Function, "test", first, last);
            }
            return;
        }
        let Some((name, next)) = self.value_name(c).or_else(|| {
            // `let (x : t) = ...`
            (self.text(c) == "(" && self.is_name(c + 1) && !self.is_capital(c + 1))
                .then(|| self.t.closes[c])
                .flatten()
                .filter(|&x| x == c + 2 || self.text(c + 2) == ":")
                .map(|x| (self.text(c + 1).to_string(), x + 1))
        }) else {
            self.tuple(c, first, last);
            return;
        };
        let next = self.skip(next, &[]);
        let value = match self.text(next) {
            "," => return self.tuple(c, first, last),
            "=" => next + 1,
            // `let x as y = ...` is a pattern too.
            ":" | "as" => match self.find(next, last, |s, k| s.text(k) == "=") {
                Some(eq) => eq + 1,
                None => last + 1,
            },
            // Parameters.
            _ if next < last => c,
            _ => last + 1,
        };
        let function = value <= last
            && (value == c
                || (self.t.keyword[value] && matches!(self.text(value), "fun" | "function")));
        let kind = if function {
            SymbolKind::Function
        } else {
            SymbolKind::Variable
        };
        self.push(name, kind, "let", first, last);
    }

    /// `let a, (b, _) = ...`: the first name stands for the item, each other
    /// one for itself.
    fn tuple(&mut self, c: usize, first: usize, last: usize) {
        let mut names = Vec::new();
        let mut k = c;
        while k <= last && self.text(k) != "=" {
            if self.is_name(k) && !self.is_capital(k) {
                names.push(k);
            } else if !matches!(self.text(k), "(" | ")" | "," | "_") {
                return;
            }
            k += 1;
        }
        if k > last {
            return;
        }
        for (n, &at) in names.iter().enumerate() {
            let (a, b) = if n == 0 { (first, last) } else { (at, at) };
            self.push(self.text(at).to_string(), SymbolKind::Variable, "let", a, b);
        }
    }

    /// The type whose parameters or name are at `c`.
    fn type_(&mut self, d: &Decl, mut c: usize) {
        let hi = d.last + 1;
        while c < hi {
            c = match self.text(c) {
                "(" => self.past(c),
                "'" => c + 2,
                "+" | "-" | "!" => c + 1,
                "_" if self.is_name(c + 1) => c + 1,
                _ => break,
            };
        }
        if !self.is_name(c) || c >= hi {
            return;
        }
        while self.text(c + 1) == "." && self.is_name(c + 2) && c + 2 < hi {
            c += 2;
        }
        let name = self.text(c).to_string();
        c += 1;
        let extension = self.text(c) == "+" && self.text(c + 1) == "=";
        let lang_kind = if extension { "type_extension" } else { "type" };
        self.push(name, SymbolKind::Type, lang_kind, d.first, d.last);
        c += usize::from(extension);
        let mut variant = false;
        while c < hi {
            match self.text(c) {
                "=" => {
                    let mut n = c + 1;
                    while matches!(self.text(n), "private" | "|") {
                        n += 1;
                    }
                    variant = false;
                    if self.text(n) == "{" && n < hi {
                        self.fields(n);
                        c = self.past(n);
                        continue;
                    }
                    // `= M.t`, `= F(X).t`: another type.
                    let path = self.is_capital(n) && matches!(self.text(n + 1), "." | "(");
                    if self.constructor_name(n).is_some() && !path && n < hi {
                        variant = true;
                        c = self.constructor(n, hi);
                        continue;
                    }
                }
                "|" if variant && self.constructor_name(c + 1).is_some() && c + 1 < hi => {
                    c = self.constructor(c + 1, hi);
                    continue;
                }
                _ => {}
            }
            c = self.past(c);
        }
    }

    /// The name of the constructor at `c`: a capitalized one, `true`,
    /// `false`, `[]`, `()` or `(::)`, which is named without parentheses.
    fn constructor_name(&self, c: usize) -> Option<String> {
        let text = self.text(c);
        if self.is_capital(c) || matches!(text, "true" | "false") {
            return Some(text.to_string());
        }
        let close = self.t.closes.get(c).copied().flatten()?;
        let inner: String = (c + 1..close.min(c + 4)).map(|k| self.text(k)).collect();
        match (text, inner.as_str()) {
            ("(", "") => Some("()".to_string()),
            ("(", "::") => Some(inner),
            ("[", "") => Some("[]".to_string()),
            _ => None,
        }
    }

    /// The constructor at `c`; returns the position after it.
    fn constructor(&mut self, c: usize, hi: usize) -> usize {
        let end = self
            .find(c, hi, |s, k| {
                matches!(s.text(k), "|" | "constraint") || (s.attribute(k) && s.text(k + 2) == "@")
            })
            .unwrap_or(hi);
        if let Some(name) = self.constructor_name(c) {
            self.push(name, SymbolKind::Constant, "constructor", c, end - 1);
        }
        self.inline_record(c, end);
        end
    }

    /// The fields of `C of { ... }` or `C : { ... } -> t` at `c`.
    fn inline_record(&mut self, c: usize, hi: usize) {
        if let Some(open) = self.find(c, hi, |s, k| s.text(k) == "{") {
            self.fields(open);
        }
    }

    /// The fields of the record type whose `{` is at `open`.
    fn fields(&mut self, open: usize) {
        let Some(close) = self.t.closes[open] else {
            return;
        };
        let mut c = open + 1;
        while c < close {
            let first = c;
            // `;` separates methods too: `a : < m : int; n : int >`.
            let mut objects = 0usize;
            while c < close && (self.text(c) != ";" || objects > 0) {
                match self.text(c) {
                    "<" if self.opens_object(c) => objects += 1,
                    ">" if !self.arrow(c - 1) => objects = objects.saturating_sub(1),
                    _ => {}
                }
                c = self.past(c);
            }
            // An attribute after the `;` belongs to the field before it.
            let mut last = c - 1;
            let next = self.skip(c + 1, &[]).min(close);
            if next > c + 1 {
                last = next - 1;
            }
            let first = self.skip(first, &[]);
            let name = self.skip(first, &["mutable"]);
            if self.is_name(name) && self.text(self.skip(name + 1, &[])) == ":" && name < c {
                self.push(
                    self.text(name).to_string(),
                    SymbolKind::Variable,
                    "field",
                    first,
                    last,
                );
            }
            c += 1;
        }
    }
}

#[cfg(test)]
mod tests;
