//! GraphQL (schema definition language and executable documents): a
//! definition scanner over the shared tokenizer's tokens.
use crate::core::{brackets_balanced, cap, finish, quote_closed, Cand, Code};
use graph_core::scan::code_index;
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Extraction, SymbolKind, TokenClass, TokenDecl};

/// Tokenizer dialect for GraphQL: `#` comments, `"""block strings"""`,
/// and `//` and `/* */` are not comments.
pub const GRAPHQL_TOKENIZER: TokenizerOptions = TokenizerOptions {
    hash_comments: true,
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    triple_quote_strings: true,
    ..TokenizerOptions::DEFAULT
};

/// Words that start a definition: a legacy space-separated `implements`
/// list stops at one of them.
const DEFINITION_WORDS: &[&str] = &[
    "schema",
    "scalar",
    "type",
    "interface",
    "union",
    "enum",
    "input",
    "directive",
    "extend",
    "query",
    "mutation",
    "subscription",
    "fragment",
];

pub(crate) fn extract(src: &str) -> Extraction {
    let mut tokens = tokenize_with(src, GRAPHQL_TOKENIZER);
    // Commas are insignificant in GraphQL, like whitespace.
    let code: Vec<usize> = code_index(&tokens, &[TokenClass::Comment])
        .into_iter()
        .filter(|&i| !(tokens[i].class == TokenClass::Punctuation && tokens[i].text == ","))
        .collect();
    if !lexically_ok(&tokens, &code) {
        return finish(tokens, Vec::new(), true);
    }
    let mut s = Scanner {
        c: Code::new(&tokens, code),
        cands: Vec::new(),
        keywords: Vec::new(),
        err: false,
    };
    s.document();
    let Scanner {
        cands,
        keywords,
        err,
        ..
    } = s;
    if !err {
        for i in keywords {
            if tokens[i].class == TokenClass::Identifier {
                tokens[i].class = TokenClass::Keyword;
            }
        }
    }
    finish(tokens, cands, err)
}

/// Balanced brackets; strings closed, and `"..."` strings on one line.
pub(crate) fn lexically_ok(tokens: &[TokenDecl], code: &[usize]) -> bool {
    let strings_ok = tokens.iter().all(|t| {
        if t.class != TokenClass::Literal || !t.text.starts_with('"') {
            return true;
        }
        if t.text.starts_with("\"\"\"") {
            quote_closed(&t.text, "\"\"\"")
        } else {
            !t.text.contains(['\n', '\r']) && quote_closed(&t.text, "\"")
        }
    });
    strings_ok && brackets_balanced(tokens, code)
}

struct Scanner<'a> {
    c: Code<'a>,
    cands: Vec<Cand>,
    keywords: Vec<usize>,
    err: bool,
}

impl Scanner<'_> {
    fn at(&self, c: usize, hi: usize) -> &str {
        self.c.at(c, hi)
    }

    fn ident(&self, c: usize, hi: usize) -> bool {
        self.c.ident(c, hi)
    }

    fn kw(&mut self, c: usize) {
        self.keywords.push(self.c.code[c]);
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        name: usize,
        kind: SymbolKind,
        lang_kind: &'static str,
        first: usize,
        last: usize,
        leaf: bool,
    ) {
        let name = cap(&self.c.tok(name).text);
        self.cands.push(Cand {
            name,
            kind,
            lang_kind,
            first: self.c.code[first],
            last: self.c.code[last],
            leaf,
        });
    }

    fn document(&mut self) {
        let hi = self.c.len();
        let mut c = 0;
        while c < hi {
            match self.definition(c, hi) {
                Some(next) => c = next,
                None => {
                    self.err = true;
                    return;
                }
            }
        }
    }

    /// The definition at `c`; the position after it.
    fn definition(&mut self, c: usize, hi: usize) -> Option<usize> {
        if self.c.string(c, hi) {
            // A description: a type-system definition must follow.
            return self.ident(c + 1, hi).then_some(c + 1);
        }
        if self.at(c, hi) == "{" {
            // An anonymous query: no symbol.
            return Some(self.c.close(c, hi)? + 1);
        }
        if !self.ident(c, hi) {
            return None;
        }
        match self.at(c, hi) {
            "query" | "mutation" | "subscription" => self.operation(c, hi),
            "fragment" => self.fragment(c, hi),
            "extend" => {
                self.kw(c);
                self.type_system(c, c + 1, hi, true)
            }
            _ => self.type_system(c, c, hi, false),
        }
    }

    /// `query|mutation|subscription [Name] [($vars)] [@dirs] { ... }`.
    fn operation(&mut self, c: usize, hi: usize) -> Option<usize> {
        let mut p = c + 1;
        let name = self.ident(p, hi).then(|| {
            p += 1;
            p - 1
        });
        if self.at(p, hi) == "(" {
            p = self.c.close(p, hi)? + 1;
        }
        p = self.directives(p, hi)?.0;
        if self.at(p, hi) != "{" {
            return None;
        }
        let close = self.c.close(p, hi)?;
        self.kw(c);
        if let Some(n) = name {
            let lk = match self.at(c, hi) {
                "query" => "query",
                "mutation" => "mutation",
                _ => "subscription",
            };
            self.push(n, SymbolKind::Function, lk, c, close, false);
        }
        Some(close + 1)
    }

    /// `fragment Name [($vars)] on Type [@dirs] { ... }` (the variables
    /// are the experimental fragment arguments).
    fn fragment(&mut self, c: usize, hi: usize) -> Option<usize> {
        if !self.ident(c + 1, hi) {
            return None;
        }
        let mut on = c + 2;
        if self.at(on, hi) == "(" {
            on = self.c.close(on, hi)? + 1;
        }
        if self.at(on, hi) != "on" || !self.ident(on + 1, hi) {
            return None;
        }
        let p = self.directives(on + 2, hi)?.0;
        if self.at(p, hi) != "{" {
            return None;
        }
        let close = self.c.close(p, hi)?;
        self.kw(c);
        self.kw(on);
        self.push(c + 1, SymbolKind::Function, "fragment", c, close, false);
        Some(close + 1)
    }

    /// `@name[(args)]` repeated from `p`: the position after them and the
    /// last token of the last one.
    fn directives(&self, mut p: usize, hi: usize) -> Option<(usize, Option<usize>)> {
        let mut last = None;
        while self.at(p, hi) == "@" && self.ident(p + 1, hi) {
            last = Some(p + 1);
            p += 2;
            if self.at(p, hi) == "(" {
                let close = self.c.close(p, hi)?;
                last = Some(close);
                p = close + 1;
            }
        }
        Some((p, last))
    }

    /// A type reference `Name`, `[Type]`, with an optional `!`: its last
    /// token.
    fn type_ref(&self, p: usize, hi: usize) -> Option<usize> {
        let last = match self.at(p, hi) {
            "[" => self.c.close(p, hi)?,
            _ if self.ident(p, hi) => p,
            _ => return None,
        };
        Some(if self.at(last + 1, hi) == "!" {
            last + 1
        } else {
            last
        })
    }

    /// A value (a default): its last token.
    fn value(&self, p: usize, hi: usize) -> Option<usize> {
        match self.at(p, hi) {
            "[" | "{" => self.c.close(p, hi),
            "-" if self.c.int(p + 1, hi) => Some(self.number(p + 1, hi)),
            _ if self.c.int(p, hi) => Some(self.number(p, hi)),
            "$" if self.ident(p + 1, hi) => Some(p + 1),
            _ if self.ident(p, hi) || p < hi && self.c.tok(p).class == TokenClass::Literal => {
                Some(p)
            }
            _ => None,
        }
    }

    /// The last token of the number starting with the numeric literal at
    /// `p`: the tokenizer splits an exponent's sign (`0.5e-3` is `0.5e`,
    /// `-`, `3`), so a `+` / `-` right after a literal ending in `e` / `E`
    /// and the digits right after it belong to the number.
    fn number(&self, p: usize, hi: usize) -> usize {
        let adjacent = |a: usize, b: usize| self.c.tok(a).span.end == self.c.tok(b).span.start;
        if self.at(p, hi).ends_with(['e', 'E'])
            && matches!(self.at(p + 1, hi), "+" | "-")
            && self.c.int(p + 2, hi)
            && adjacent(p, p + 1)
            && adjacent(p + 1, p + 2)
        {
            p + 2
        } else {
            p
        }
    }

    /// `Name | Name ...` after an optional leading `|`: its last token.
    fn bar_list(&self, mut p: usize, hi: usize) -> Option<usize> {
        if self.at(p, hi) == "|" {
            p += 1;
        }
        if !self.ident(p, hi) {
            return None;
        }
        while self.at(p + 1, hi) == "|" && self.ident(p + 2, hi) {
            p += 2;
        }
        Some(p)
    }

    /// A type-system definition whose keyword is at `k` (`c` is its first
    /// token: `k`, or `extend`).
    fn type_system(&mut self, c: usize, k: usize, hi: usize, extend: bool) -> Option<usize> {
        if !self.ident(k, hi) {
            return None;
        }
        let word = self.at(k, hi).to_string();
        // An extension's lang_kind says what it extends.
        let lk_of = |own: &'static str| -> &'static str {
            if !extend {
                return own;
            }
            match own {
                "schema" => "extend_schema",
                "scalar" => "extend_scalar",
                "type" => "extend_type",
                "interface" => "extend_interface",
                "input" => "extend_input",
                "enum" => "extend_enum",
                _ => "extend_union",
            }
        };
        let (last, name, kind, lk) = match word.as_str() {
            "schema" => {
                let (p, dirs) = self.directives(k + 1, hi)?;
                let last = if self.at(p, hi) == "{" {
                    let close = self.c.close(p, hi)?;
                    self.schema_body(p + 1, close)?;
                    close
                } else if extend {
                    dirs?
                } else {
                    return None;
                };
                (last, k, SymbolKind::Other, lk_of("schema"))
            }
            "scalar" => {
                if !self.ident(k + 1, hi) {
                    return None;
                }
                let (_, dirs) = self.directives(k + 2, hi)?;
                (
                    dirs.unwrap_or(k + 1),
                    k + 1,
                    SymbolKind::Type,
                    lk_of("scalar"),
                )
            }
            "type" | "interface" | "input" | "enum" => {
                if !self.ident(k + 1, hi) {
                    return None;
                }
                let mut p = k + 2;
                let mut last = k + 1;
                if word != "input" && word != "enum" && self.at(p, hi) == "implements" {
                    self.kw(p);
                    last = self.implements(p + 1, hi)?;
                    p = last + 1;
                }
                let (p, dirs) = self.directives(p, hi)?;
                last = dirs.unwrap_or(last);
                let lk = match word.as_str() {
                    "type" => "type",
                    "interface" => "interface",
                    "input" => "input",
                    _ => "enum",
                };
                let symbol = self.cands.len();
                // The definition's own symbol comes first; its fields follow.
                self.push(k + 1, SymbolKind::Type, lk_of(lk), c, last, false);
                if self.at(p, hi) == "{" {
                    let close = self.c.close(p, hi)?;
                    if word == "enum" {
                        self.enum_body(p + 1, close)?;
                    } else {
                        self.fields(p + 1, close)?;
                    }
                    self.cands[symbol].last = self.c.code[close];
                    last = close;
                }
                self.kw(k);
                return Some(last + 1);
            }
            "union" => {
                if !self.ident(k + 1, hi) {
                    return None;
                }
                let (p, dirs) = self.directives(k + 2, hi)?;
                let last = if self.at(p, hi) == "=" {
                    self.bar_list(p + 1, hi)?
                } else {
                    dirs.unwrap_or(k + 1)
                };
                (last, k + 1, SymbolKind::Type, lk_of("union"))
            }
            "directive" if !extend => {
                if self.at(k + 1, hi) != "@" || !self.ident(k + 2, hi) {
                    return None;
                }
                let mut p = k + 3;
                if self.at(p, hi) == "(" {
                    p = self.c.close(p, hi)? + 1;
                }
                if self.at(p, hi) == "repeatable" {
                    self.kw(p);
                    p += 1;
                }
                if self.at(p, hi) != "on" {
                    return None;
                }
                self.kw(p);
                let last = self.bar_list(p + 1, hi)?;
                (last, k + 2, SymbolKind::Other, "directive")
            }
            _ => return None,
        };
        self.kw(k);
        self.push(name, kind, lk, c, last, false);
        Some(last + 1)
    }

    /// The interfaces after `implements` at `p`: `[&] A & B`, or the legacy
    /// `A B` (also `A, B`), which stops at a word that starts a definition.
    fn implements(&self, mut p: usize, hi: usize) -> Option<usize> {
        if self.at(p, hi) == "&" {
            p += 1;
        }
        let mut last = None;
        let mut need = true;
        while self.ident(p, hi) && (need || !DEFINITION_WORDS.contains(&self.at(p, hi))) {
            last = Some(p);
            p += 1;
            need = self.at(p, hi) == "&";
            if need {
                p += 1;
            }
        }
        last
    }

    /// `query: Query` entries of a `schema { ... }` body in `lo..hi`.
    fn schema_body(&self, mut p: usize, hi: usize) -> Option<()> {
        while p < hi {
            if self.c.string(p, hi) {
                p += 1;
                continue;
            }
            if !self.ident(p, hi) || self.at(p + 1, hi) != ":" || !self.ident(p + 2, hi) {
                return None;
            }
            p += 3;
        }
        Some(())
    }

    /// Field definitions `[description] name[(args)]: Type [= default]
    /// [@dirs]` in `lo..hi`.
    fn fields(&mut self, mut p: usize, hi: usize) -> Option<()> {
        while p < hi {
            if self.c.string(p, hi) {
                p += 1;
                continue;
            }
            if !self.ident(p, hi) {
                return None;
            }
            let mut q = p + 1;
            if self.at(q, hi) == "(" {
                q = self.c.close(q, hi)? + 1;
            }
            if self.at(q, hi) != ":" {
                return None;
            }
            let mut last = self.type_ref(q + 1, hi)?;
            if self.at(last + 1, hi) == "=" {
                last = self.value(last + 2, hi)?;
            }
            let (_, dirs) = self.directives(last + 1, hi)?;
            let last = dirs.unwrap_or(last);
            self.push(p, SymbolKind::Variable, "field", p, last, true);
            p = last + 1;
        }
        Some(())
    }

    /// Enum values `[description] NAME [@dirs]` in `lo..hi`.
    fn enum_body(&mut self, mut p: usize, hi: usize) -> Option<()> {
        while p < hi {
            if self.c.string(p, hi) {
                p += 1;
                continue;
            }
            if !self.ident(p, hi) {
                return None;
            }
            let (_, dirs) = self.directives(p + 1, hi)?;
            let last = dirs.unwrap_or(p);
            self.push(p, SymbolKind::Constant, "enum_value", p, last, true);
            p = last + 1;
        }
        Some(())
    }
}
