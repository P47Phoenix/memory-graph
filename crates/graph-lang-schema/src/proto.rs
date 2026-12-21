//! Protobuf (proto2, proto3 and editions): a declaration scanner over the
//! default tokenizer's tokens.
use crate::core::{brackets_balanced, cap, finish, quote_closed, Cand, Code, MAX_DEPTH};
use graph_core::scan::code_index;
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Extraction, SymbolKind, TokenClass, TokenDecl};

/// Tokenizer dialect for Protobuf: the default (`//` and `/* */`
/// comments, `"..."` strings), so a `.proto` file's tokens are what they
/// were before it had an extractor.
pub const PROTO_TOKENIZER: TokenizerOptions = TokenizerOptions::DEFAULT;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Top,
    Message,
    Enum,
    Service,
}

pub(crate) fn extract(src: &str) -> Extraction {
    let mut tokens = tokenize_with(src, PROTO_TOKENIZER);
    let code = code_index(&tokens, &[TokenClass::Comment]);
    if !lexically_ok(&tokens, &code) {
        return finish(tokens, Vec::new(), true);
    }
    let c = Code::new(&tokens, code);
    let mut s = Scanner {
        c,
        cands: Vec::new(),
        keywords: Vec::new(),
        err: false,
    };
    let hi = s.c.len();
    s.body(0, hi, Ctx::Top, 0);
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

/// Balanced brackets, closed strings with no line break inside, closed
/// block comments.
pub(crate) fn lexically_ok(tokens: &[TokenDecl], code: &[usize]) -> bool {
    let strings_ok = tokens.iter().all(|t| match t.class {
        TokenClass::Literal if t.text.starts_with('"') => {
            !t.text.contains(['\n', '\r']) && quote_closed(&t.text, "\"")
        }
        TokenClass::Comment if t.text.starts_with("/*") => {
            t.text.len() >= 4 && t.text.ends_with("*/")
        }
        _ => true,
    });
    strings_ok && brackets_balanced(tokens, code)
}

struct Scanner<'a> {
    c: Code<'a>,
    cands: Vec<Cand>,
    /// Token indices to class `keyword`.
    keywords: Vec<usize>,
    err: bool,
}

const LABELS: &[&str] = &["optional", "required", "repeated"];

/// The words the scanner looks for at the start of a statement.
const WORDS: &[&str] = &[
    "syntax",
    "edition",
    "import",
    "option",
    "package",
    "message",
    "enum",
    "service",
    "extend",
    "oneof",
    "reserved",
    "extensions",
    "rpc",
    "export",
    "local",
];

impl Scanner<'_> {
    fn at(&self, c: usize, hi: usize) -> &str {
        self.c.at(c, hi)
    }

    /// The keyword at `c` (an identifier in [`WORDS`]), or `""`.
    fn word(&self, c: usize, hi: usize) -> &'static str {
        if !self.c.ident(c, hi) {
            return "";
        }
        let t = self.at(c, hi);
        WORDS.iter().find(|w| **w == t).copied().unwrap_or("")
    }

    fn kw(&mut self, c: usize) {
        self.keywords.push(self.c.code[c]);
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        name: String,
        kind: SymbolKind,
        lang_kind: &'static str,
        first: usize,
        last: usize,
        leaf: bool,
    ) {
        self.cands.push(Cand {
            name: cap(&name),
            kind,
            lang_kind,
            first: self.c.code[first],
            last: self.c.code[last],
            leaf,
        });
    }

    fn fail(&mut self) -> usize {
        self.err = true;
        usize::MAX
    }

    /// The statements of a body (or the file) in code positions `lo..hi`.
    fn body(&mut self, lo: usize, hi: usize, ctx: Ctx, depth: usize) {
        let mut c = lo;
        while c < hi && !self.err {
            let next = match ctx {
                Ctx::Top => self.top(c, hi, depth),
                Ctx::Message => self.message_stmt(c, hi, depth),
                Ctx::Enum => self.enum_stmt(c, hi),
                Ctx::Service => self.service_stmt(c, hi),
            };
            debug_assert!(self.err || next > c);
            c = next;
        }
    }

    /// The `;` ending the statement at `c`, jumping over bracketed groups
    /// (option aggregates `{ ... }`, field options `[ ... ]`).
    fn semi(&self, mut c: usize, hi: usize) -> Option<usize> {
        while c < hi {
            match self.at(c, hi) {
                ";" => return Some(c),
                "(" | "[" | "{" => c = self.c.close(c, hi)? + 1,
                _ => c += 1,
            }
        }
        None
    }

    /// The end of an unrecognized statement at `c`: its `;`, or the `}` of
    /// the first `{ ... }` block in it.
    fn stmt_end(&self, mut c: usize, hi: usize) -> Option<usize> {
        while c < hi {
            match self.at(c, hi) {
                ";" => return Some(c),
                "{" => return self.c.close(c, hi),
                "(" | "[" => c = self.c.close(c, hi)? + 1,
                _ => c += 1,
            }
        }
        None
    }

    /// A dotted name at `c` (`a.b.C`, `.a.b.C`): its text and the position
    /// after it.
    fn dotted(&self, mut c: usize, hi: usize) -> Option<(String, usize)> {
        let mut name = String::new();
        let mut want_ident = true;
        if self.at(c, hi) == "." {
            name.push('.');
            c += 1;
        }
        while c < hi {
            if want_ident && self.c.ident(c, hi) {
                name.push_str(self.at(c, hi));
            } else if !want_ident && self.at(c, hi) == "." {
                name.push('.');
            } else {
                break;
            }
            want_ident = !want_ident;
            c += 1;
        }
        (!want_ident).then_some((name, c))
    }

    /// `kw NAME {` at `c`: the position of the `{`.
    fn named_block(&self, c: usize, hi: usize) -> Option<usize> {
        (self.c.ident(c + 1, hi) && self.at(c + 2, hi) == "{").then_some(c + 2)
    }

    /// A declaration from `c` whose body opens at `open`: a symbol, then
    /// its body scanned in `ctx` (unless nested deeper than `MAX_DEPTH`).
    #[allow(clippy::too_many_arguments)]
    fn decl(
        &mut self,
        c: usize,
        open: usize,
        hi: usize,
        name: String,
        kind: SymbolKind,
        lang_kind: &'static str,
        ctx: Ctx,
        depth: usize,
    ) -> usize {
        let Some(close) = self.c.close(open, hi) else {
            return self.fail();
        };
        self.push(name, kind, lang_kind, c, close, false);
        if depth + 1 < MAX_DEPTH {
            self.body(open + 1, close, ctx, depth + 1);
        }
        close + 1
    }

    fn top(&mut self, c: usize, hi: usize, depth: usize) -> usize {
        if !self.c.ident(c, hi) {
            return if self.at(c, hi) == ";" {
                c + 1
            } else {
                self.fail()
            };
        }
        match self.word(c, hi) {
            kw @ ("syntax" | "edition" | "import" | "option") => {
                let Some(end) = self.semi(c + 1, hi) else {
                    return self.fail();
                };
                self.kw(c);
                if kw == "import" && matches!(self.at(c + 1, hi), "public" | "weak" | "option") {
                    self.kw(c + 1);
                }
                end + 1
            }
            "package" => match self.dotted(c + 1, hi) {
                Some((name, e)) if self.at(e, hi) == ";" => {
                    self.kw(c);
                    self.push(name, SymbolKind::Module, "package", c, e, false);
                    e + 1
                }
                _ => self.fail(),
            },
            "message" | "enum" | "service" | "export" | "local" => self
                .named_decl(c, hi, &["message", "enum", "service"], depth)
                .unwrap_or_else(|| self.fail()),
            "extend" => self.extend(c, hi, depth).unwrap_or_else(|| self.fail()),
            _ => self.fail(),
        }
    }

    /// `[export | local] message|enum|service|oneof NAME { ... }` at `c`
    /// (the edition 2024 visibility word only before `message` and
    /// `enum`), when its keyword is in `allowed`.
    fn named_decl(&mut self, c: usize, hi: usize, allowed: &[&str], depth: usize) -> Option<usize> {
        let vis = matches!(self.word(c, hi), "export" | "local");
        let k = if vis { c + 1 } else { c };
        let kw = self.word(k, hi);
        if !allowed.contains(&kw) || (vis && !matches!(kw, "message" | "enum")) {
            return None;
        }
        let open = self.named_block(k, hi)?;
        let (kind, lk, ctx) = match kw {
            "message" => (SymbolKind::Type, "message", Ctx::Message),
            "enum" => (SymbolKind::Type, "enum", Ctx::Enum),
            "service" => (SymbolKind::Type, "service", Ctx::Service),
            _ => (SymbolKind::Other, "oneof", Ctx::Message),
        };
        if vis {
            self.kw(c);
        }
        self.kw(k);
        let name = self.at(k + 1, hi).to_string();
        Some(self.decl(c, open, hi, name, kind, lk, ctx, depth))
    }

    /// `extend Type.Name { fields }`.
    fn extend(&mut self, c: usize, hi: usize, depth: usize) -> Option<usize> {
        let (name, open) = self.dotted(c + 1, hi)?;
        if self.at(open, hi) != "{" {
            return None;
        }
        self.kw(c);
        Some(self.decl(
            c,
            open,
            hi,
            name,
            SymbolKind::Other,
            "extend",
            Ctx::Message,
            depth,
        ))
    }

    fn message_stmt(&mut self, c: usize, hi: usize, depth: usize) -> usize {
        if self.at(c, hi) == ";" {
            return c + 1;
        }
        if self.c.ident(c, hi) {
            match self.word(c, hi) {
                "message" | "enum" | "oneof" | "export" | "local" => {
                    let allowed = &["message", "enum", "oneof"];
                    if let Some(next) = self.named_decl(c, hi, allowed, depth) {
                        return next;
                    }
                }
                "extend" => {
                    if let Some(next) = self.extend(c, hi, depth) {
                        return next;
                    }
                }
                "option" | "reserved" | "extensions"
                    if !matches!(self.at(c + 1, hi), "=" | ".")
                        && !self.keyword_typed_field(c, hi) =>
                {
                    let Some(end) = self.semi(c + 1, hi) else {
                        return self.fail();
                    };
                    self.kw(c);
                    return end + 1;
                }
                _ => {}
            }
            if let Some(next) = self.group(c, hi, depth) {
                return next;
            }
        }
        let Some(end) = self.stmt_end(c, hi) else {
            return self.fail();
        };
        if self.at(end, hi) == ";" {
            self.field(c, end);
        }
        end + 1
    }

    /// `option x = 1;` (also `reserved` / `extensions`) is a field whose type
    /// is named like the keyword: no built-in message option takes an
    /// integer (custom ones are written `option (name) = ...`), and
    /// `reserved` / `extensions` never take `name = N`.
    fn keyword_typed_field(&self, c: usize, hi: usize) -> bool {
        self.c.ident(c + 1, hi)
            && self.at(c + 2, hi) == "="
            && self.c.int(c + 3, hi)
            && matches!(self.at(c + 4, hi), ";" | "[")
    }

    /// proto2 `[label] group Name = N [options] { fields }`.
    fn group(&mut self, c: usize, hi: usize, depth: usize) -> Option<usize> {
        let label = LABELS.contains(&self.at(c, hi));
        let g = if label { c + 1 } else { c };
        if self.at(g, hi) != "group" || !self.c.ident(g + 1, hi) || self.at(g + 2, hi) != "=" {
            return None;
        }
        if !self.c.int(g + 3, hi) {
            return None;
        }
        let mut open = g + 4;
        if self.at(open, hi) == "[" {
            open = self.c.close(open, hi)? + 1;
        }
        if self.at(open, hi) != "{" {
            return None;
        }
        if label {
            self.kw(c);
        }
        self.kw(g);
        let name = self.at(g + 1, hi).to_string();
        Some(self.decl(
            c,
            open,
            hi,
            name,
            SymbolKind::Variable,
            "group",
            Ctx::Message,
            depth,
        ))
    }

    /// A field `[label] Type name = N [options];` (or `map<K, V> name =
    /// N;`) in `c..=end` (`end` is its `;`): a symbol when it has that shape.
    fn field(&mut self, c: usize, end: usize) {
        let mut eq = c;
        while eq < end && self.at(eq, end) != "=" {
            match self.at(eq, end) {
                "(" | "[" | "{" => return,
                _ => eq += 1,
            }
        }
        if eq >= end || eq < c + 2 || !self.c.ident(eq - 1, end) || !self.c.int(eq + 1, end) {
            return;
        }
        let labeled = LABELS.contains(&self.at(c, end));
        if labeled && eq > c + 2 {
            self.kw(c);
        }
        let ty = if labeled { c + 1 } else { c };
        if self.at(ty, end) == "map" && self.at(ty + 1, end) == "<" {
            self.kw(ty);
        }
        let name = self.at(eq - 1, end).to_string();
        self.push(name, SymbolKind::Variable, "field", c, end, true);
    }

    fn enum_stmt(&mut self, c: usize, hi: usize) -> usize {
        if self.at(c, hi) == ";" {
            return c + 1;
        }
        let w = self.word(c, hi);
        if self.c.ident(c, hi) && self.at(c + 1, hi) == "=" {
            let Some(end) = self.semi(c + 2, hi) else {
                return self.fail();
            };
            let name = self.at(c, hi).to_string();
            self.push(name, SymbolKind::Constant, "enum_value", c, end, true);
            return end + 1;
        }
        if matches!(w, "option" | "reserved") && self.at(c + 1, hi) != "." {
            let Some(end) = self.semi(c + 1, hi) else {
                return self.fail();
            };
            self.kw(c);
            return end + 1;
        }
        match self.stmt_end(c, hi) {
            Some(end) => end + 1,
            None => self.fail(),
        }
    }

    fn service_stmt(&mut self, c: usize, hi: usize) -> usize {
        if self.at(c, hi) == ";" {
            return c + 1;
        }
        let w = self.word(c, hi);
        if w == "rpc" {
            if let Some(end) = self.rpc(c, hi) {
                let name = self.at(c + 1, hi).to_string();
                self.push(name, SymbolKind::Method, "rpc", c, end, false);
                return end + 1;
            }
        }
        if w == "option" && self.at(c + 1, hi) != "." {
            let Some(end) = self.semi(c + 1, hi) else {
                return self.fail();
            };
            self.kw(c);
            return end + 1;
        }
        match self.stmt_end(c, hi) {
            Some(end) => end + 1,
            None => self.fail(),
        }
    }

    /// `rpc Name ([stream] Req) returns ([stream] Resp) (; | { options })`
    /// at `c`: the position of its last token.
    fn rpc(&mut self, c: usize, hi: usize) -> Option<usize> {
        if !self.c.ident(c + 1, hi) || self.at(c + 2, hi) != "(" {
            return None;
        }
        let p1 = self.c.close(c + 2, hi)?;
        if self.at(p1 + 1, hi) != "returns" || self.at(p1 + 2, hi) != "(" {
            return None;
        }
        let p2 = self.c.close(p1 + 2, hi)?;
        let end = match self.at(p2 + 1, hi) {
            ";" => p2 + 1,
            "{" => self.c.close(p2 + 1, hi)?,
            _ => return None,
        };
        if end > p2 + 1 {
            // The body holds `option` statements: class their words only.
            let mut o = p2 + 2;
            while o < end {
                if self.word(o, end) == "option" {
                    self.kw(o);
                }
                o = self.semi(o, end).unwrap_or(end) + 1;
            }
        }
        self.kw(c);
        self.kw(p1 + 1);
        for open in [c + 2, p1 + 2] {
            if self.at(open + 1, hi) == "stream" && self.c.ident(open + 2, hi) {
                self.kw(open + 1);
            }
        }
        Some(end)
    }
}
