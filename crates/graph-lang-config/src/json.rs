//! JSON and JSON5: the shared tokenizer's tokens, unchanged, and object
//! members found over them with the bracket close table (no recursion past
//! [`MAX_DEPTH`], so nesting deeper than that costs nothing).
//!
//! A member is a key (a string, or in JSON5 also a bare name) followed by
//! `:`; its span runs from the key through the last token of its value
//! (before the `,` or the closing brace). Comments (`//`, `/* */`) and
//! trailing commas are accepted, so `tsconfig.json` and other JSON with
//! comments get symbols too.
use crate::{cap, within_caps, JSON5_TOKENIZER, MAX_DEPTH, MAX_SYMBOLS};
use graph_core::scan::{code_close_table, code_index, span_between};
use graph_core::tokenizer::{tokenize_with, TokenizerOptions};
use graph_core::{Extraction, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub(crate) fn extract(src: &str, json5: bool) -> Extraction {
    let opts = if json5 {
        JSON5_TOKENIZER
    } else {
        TokenizerOptions::DEFAULT
    };
    let tokens = tokenize_with(src, opts);
    let code = code_index(&tokens, &[TokenClass::Comment]);
    let has_errors = !balanced(&tokens, &code) || tokens.iter().any(|t| bad_token(t, json5));
    let symbols = if has_errors {
        Vec::new()
    } else {
        let mut s = Scanner {
            tokens: &tokens,
            code: &code,
            closes: code_close_table(&tokens, &code),
            json5,
            out: Vec::new(),
        };
        let mut c = 0;
        while c < code.len() && s.out.len() < MAX_SYMBOLS {
            match s.closes[c] {
                Some(close) => {
                    s.group(c, close, 1);
                    c = close + 1;
                }
                None => c += 1,
            }
        }
        s.out
    };
    Extraction {
        symbols,
        tokens,
        has_errors,
    }
}

/// Whether `( [ {` and `) ] }` pair up among the code tokens.
fn balanced(tokens: &[TokenDecl], code: &[usize]) -> bool {
    let mut stack = Vec::new();
    for &i in code {
        match tokens[i].text.as_str() {
            "(" => stack.push(")"),
            "[" => stack.push("]"),
            "{" => stack.push("}"),
            t @ (")" | "]" | "}") if stack.pop() != Some(t) => return false,
            _ => {}
        }
    }
    stack.is_empty()
}

/// An unterminated string or block comment, or (plain JSON) a string
/// holding a line break.
fn bad_token(t: &TokenDecl, json5: bool) -> bool {
    let s = t.text.as_str();
    match t.class {
        TokenClass::Comment => s.starts_with("/*") && (s.len() < 4 || !s.ends_with("*/")),
        TokenClass::Literal => {
            let q = match s.as_bytes().first() {
                Some(b'"') => b'"',
                Some(b'\'') if json5 => b'\'',
                _ => return false,
            };
            !closed(s.as_bytes(), q) || (!json5 && s.contains('\n'))
        }
        _ => false,
    }
}

/// Whether a string literal ends with an unescaped closing quote.
fn closed(b: &[u8], q: u8) -> bool {
    if b.len() < 2 || b[b.len() - 1] != q {
        return false;
    }
    let backslashes = b[1..b.len() - 1]
        .iter()
        .rev()
        .take_while(|&&c| c == b'\\')
        .count();
    backslashes % 2 == 0
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    closes: Vec<Option<usize>>,
    json5: bool,
    out: Vec<SymbolDecl>,
}

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    /// The name of a key token, or `None` if `c` cannot be a key.
    fn key_name(&self, c: usize) -> Option<String> {
        let t = self.tok(c);
        let s = t.text.as_str();
        match t.class {
            TokenClass::Literal if s.starts_with('"') || (self.json5 && s.starts_with('\'')) => {
                Some(cap(&s[1..s.len() - 1]))
            }
            TokenClass::Identifier | TokenClass::Keyword if self.json5 => Some(cap(s)),
            _ => None,
        }
    }

    /// The group opening at code position `open` (closing at `close`).
    /// `level` is the depth of the keys directly in it, when it is an
    /// object; an array takes a level itself.
    fn group(&mut self, open: usize, close: usize, level: usize) {
        match self.text(open) {
            "{" => self.members(open + 1, close, level),
            "[" => {
                if level >= MAX_DEPTH {
                    return;
                }
                let mut c = open + 1;
                while c < close && self.out.len() < MAX_SYMBOLS {
                    match self.closes[c].filter(|&cl| cl < close) {
                        Some(cl) => {
                            self.group(c, cl, level + 1);
                            c = cl + 1;
                        }
                        None => c += 1,
                    }
                }
            }
            _ => {}
        }
    }

    fn members(&mut self, lo: usize, hi: usize, level: usize) {
        let mut c = lo;
        while c < hi && within_caps(level, self.out.len()) {
            // The member's extent: up to the next `,` at this level.
            let mut e = c;
            let mut last = None;
            while e < hi && self.text(e) != "," {
                let end = self.closes[e].filter(|&cl| cl < hi).unwrap_or(e);
                last = Some(end);
                e = end + 1;
            }
            if let Some(last) = last {
                let key = (last > c && self.text(c + 1) == ":")
                    .then(|| self.key_name(c))
                    .flatten();
                if let Some(name) = key.filter(|n| !n.is_empty()) {
                    let span = span_between(&self.tok(c).span, &self.tok(last).span);
                    self.out.push(SymbolDecl::new(
                        name,
                        SymbolKind::Variable,
                        Some("key".to_string()),
                        span,
                    ));
                    let v = c + 2;
                    if level < MAX_DEPTH && v <= last {
                        if let Some(cl) = self.closes[v].filter(|&cl| cl == last) {
                            self.group(v, cl, level + 1);
                        }
                    }
                }
            }
            c = e + 1;
        }
    }
}
