//! ZON, Zig's data notation (`build.zig.zon`): the keys of the file's root
//! literal `.{ .name = value, ... }`, as the `config` extractors do for
//! JSON and TOML.
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::TOKENIZER_VERSION;
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

use crate::{lex, unquoted, KEYWORDS};

/// ZON (`.zon`): a key `.name = value` of the root literal, or of a literal
/// that is the value of a key, down to depth 3, is a Variable of lang_kind
/// `key` named by its last segment (`.@"a-b"` is `a-b`) that spans its value.
/// Keys inside a list element (`.{ .{ .a = 1 } }`) are not symbols, a file
/// has at most [`MAX_SYMBOLS`], and keys at depth 3 are found only until it
/// has [`MAX_DEEP`], so a data file does not flood the index. Any other root
/// value gives tokens only.
pub struct ZonExtractor;

/// Every `lang_kind` the ZON extractor emits.
pub const ZON_LANG_KINDS: &[&str] = &["key"];

/// Deepest level of keys that are symbols.
const LEVELS: usize = 3;

/// The most symbols of one file.
pub const MAX_SYMBOLS: usize = 5_000;

/// Keys at the deepest level are symbols only while a file has fewer.
pub const MAX_DEEP: usize = 2_000;

impl Extractor for ZonExtractor {
    fn language(&self) -> &str {
        "zon"
    }

    fn extensions(&self) -> &[&str] {
        &["zon"]
    }

    fn version(&self) -> String {
        format!("zon-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let (mut tokens, has_errors) = lex::tokenize(source);
        let mut out = Vec::new();
        if !has_errors {
            let code = code_index(&tokens, &[TokenClass::Comment]);
            let toks: Vec<&TokenDecl> = code.iter().map(|&i| &tokens[i]).collect();
            let closes = code_close_table(&tokens, &code);
            if let Some((lo, hi)) = literal(&toks, &closes, 0, toks.len()) {
                keys(&toks, &closes, lo, hi, 1, &mut out);
            }
        }
        mark_keywords(&mut tokens, KEYWORDS, |t, i| {
            i > 0 && t[i - 1].text == "." && t[i - 1].span.end == t[i].span.start
        });
        Extraction {
            symbols: out,
            tokens,
            has_errors,
        }
    }
}

/// The body of the literal `.{ ... }` at `c`.
fn literal(
    toks: &[&TokenDecl],
    closes: &[Option<usize>],
    c: usize,
    hi: usize,
) -> Option<(usize, usize)> {
    (c + 1 < hi && toks[c].text == "." && toks[c + 1].text == "{").then_some(())?;
    closes[c + 1].filter(|&x| x < hi).map(|x| (c + 2, x))
}

/// Records the keys at `level` in the literal body `[lo, hi)`.
fn keys(
    toks: &[&TokenDecl],
    closes: &[Option<usize>],
    lo: usize,
    hi: usize,
    level: usize,
    out: &mut Vec<SymbolDecl>,
) {
    let mut c = lo;
    while c < hi {
        let start = c;
        while c < hi && toks[c].text != "," {
            c = match toks[c].text.as_str() {
                "{" | "[" | "(" => closes[c].filter(|&x| x < hi).unwrap_or(c) + 1,
                _ => c + 1,
            };
        }
        let end = c;
        c += 1;
        if start + 3 >= end
            || toks[start].text != "."
            || toks[start + 1].class != TokenClass::Identifier
            || toks[start + 2].text != "="
        {
            continue;
        }
        if out.len() >= MAX_SYMBOLS || (level == LEVELS && out.len() >= MAX_DEEP) {
            return;
        }
        out.push(SymbolDecl::new(
            unquoted(&toks[start + 1].text),
            SymbolKind::Variable,
            Some("key".to_string()),
            span_between(&toks[start].span, &toks[end - 1].span),
        ));
        if level < LEVELS {
            if let Some((lo, hi)) = literal(toks, closes, start + 3, end) {
                keys(toks, closes, lo, hi, level + 1, out);
            }
        }
    }
}
