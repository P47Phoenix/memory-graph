//! EDN, Clojure's data notation (`deps.edn`, `shadow-cljs.edn`): the keys of
//! the file's root map, as the `config` extractors do for JSON and TOML.
use graph_core::tokenizer::TOKENIZER_VERSION;
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind};

use crate::reader::{Form, Reader};
use crate::{cut, extraction, is_name};

/// EDN (`.edn`): a key of the root map (the first form of the file, which may
/// have a tag), or of a map that is the value of a key, down to depth 3, is a
/// Variable of lang_kind `key` that spans its value. A keyword is named
/// without its colons (`:mvn/version` is `mvn/version`), a symbol as written,
/// a string by its text; other keys are not symbols. Keys inside a vector,
/// list or set are not symbols, a file has at most [`MAX_SYMBOLS`], and keys
/// at depth 3 are found only until it has [`MAX_DEEP`], so a data file does
/// not flood the index. Any other root value gives tokens only.
pub struct EdnExtractor;

/// Every `lang_kind` the EDN extractor emits.
pub const EDN_LANG_KINDS: &[&str] = &["key"];

/// Deepest level of keys that are symbols.
const LEVELS: usize = 3;

/// The most symbols of one file.
pub const MAX_SYMBOLS: usize = 5_000;

/// Keys at the deepest level are symbols only while a file has fewer.
pub const MAX_DEEP: usize = 2_000;

impl Extractor for EdnExtractor {
    fn language(&self) -> &str {
        "edn"
    }

    fn extensions(&self) -> &[&str] {
        &["edn"]
    }

    fn version(&self) -> String {
        format!("edn-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        extraction(source, |r| {
            let mut out = Vec::new();
            if let Some(root) = r.form(0, r.elems.len()) {
                keys(r, &root, 1, &mut out);
            }
            out
        })
    }
}

/// Records the keys at `level` in `f`, if it is a map.
fn keys(r: &Reader, f: &Form, level: usize, out: &mut Vec<SymbolDecl>) {
    if !r.is_open(f.base, "{") || r.is_set(f) {
        return;
    }
    let Some(close) = r.closes[f.base] else {
        return;
    };
    let mut at = f.base + 1;
    while let Some(k) = r.form(at, close) {
        let Some(v) = r.form(k.end, close) else {
            return;
        };
        at = v.end;
        let Some(name) = name(r, &k) else { continue };
        if out.len() >= MAX_SYMBOLS || (level == LEVELS && out.len() >= MAX_DEEP) {
            return;
        }
        out.push(SymbolDecl::new(
            cut(name),
            SymbolKind::Variable,
            Some("key".to_string()),
            r.span(k.start, v.end - 1),
        ));
        if level < LEVELS {
            keys(r, &v, level + 1, out);
        }
    }
}

/// The name of the key `k`.
fn name(r: &Reader, k: &Form) -> Option<String> {
    let first = &r.toks[r.elems[k.base].first].text;
    let name = match r.atom(k) {
        Some(a) if a.starts_with(':') => a.trim_start_matches(':').to_string(),
        Some(a) => Some(a).filter(|a| is_name(a))?,
        None if k.quoted => return None,
        None => first
            .strip_prefix('"')?
            .strip_suffix('"')?
            .trim()
            .to_string(),
    };
    (!name.is_empty()).then_some(name)
}
