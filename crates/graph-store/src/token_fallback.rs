//! The identifier-token fallback for files with no symbols (issue #426).
//!
//! Files whose language has no symbol extractor are stored as tokens only,
//! so a symbol lookup finds nothing in them. These helpers answer from
//! their identifier tokens instead, at query time: no stored rows, and
//! built only from existing [`StoreRead`] calls (`describe`, `search`,
//! `file_tokens`, `search_symbols`, the node walk), so they work the same
//! on an embedded store, a snapshot, a scoped view and a `RemoteStore`,
//! with no change to the traits or the wire protocol.
//!
//! They are free functions here, not trait methods, so the MCP tools and
//! the CLI `symbols` command share one implementation.
//!
//! Limits (documented in `docs/mcp.md` and the querying guide):
//! - every use of a name is a match, not only its declaration;
//! - the fallback tokenizer has no keyword class, so words like `if` are
//!   identifiers too;
//! - matching is exact-case only (the token dictionary is exact);
//! - wildcard patterns are not covered (they would need a dictionary scan
//!   inside the store);
//! - at most [`MAX_FALLBACK_LANGUAGES`] languages are searched per lookup
//!   (without a `language` or `file` filter); the rest are counted in
//!   [`TokenMatches::languages_skipped`];
//! - a file stored with no language at all (a null language, not the
//!   `unknown` of an extension-less file, which is covered) is not covered
//!   by [`token_matches`], though [`identifier_outline`] still outlines it.
use crate::{parse_symbol_pattern, Query, StoreError, StoreRead, SymbolPattern, SymbolQuery};
use graph_core::{NodeKind, Span, TokenClass};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

type Result<T> = std::result::Result<T, StoreError>;

/// The cap on [`token_matches`] when the caller gives no limit (the CLI
/// without `--limit`).
pub const DEFAULT_TOKEN_MATCH_LIMIT: usize = 50;

/// The most languages without symbols [`token_matches`] searches in one
/// lookup (one `search` each; over `--server` one RPC each). Unknown
/// extensions become languages of their own, so the set is open-ended.
/// The languages with the most tokens in scope come first (then by name);
/// a `language` or `file` filter is not capped.
pub const MAX_FALLBACK_LANGUAGES: usize = 16;

/// One identifier token whose text is exactly the name looked up, in a file
/// of a language with no symbols. A use of the name, not a declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenMatch {
    pub org: String,
    pub repo: String,
    pub file: String,
    pub language: Option<String>,
    pub text: String,
    pub span: Option<Span>,
}

/// The answer of [`token_matches`]: at most `limit` rows, and whether more
/// were (or may have been) left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenMatches {
    pub items: Vec<TokenMatch>,
    /// More rows matched than `limit`, or languages were skipped.
    pub truncated: bool,
    /// Languages without symbols in scope that were not searched (past
    /// [`MAX_FALLBACK_LANGUAGES`]); pass `language` to search one of them.
    #[serde(default)]
    pub languages_skipped: usize,
}

/// The filters of a symbol lookup that [`token_matches`] honours (those of
/// a [`SymbolQuery`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenFilters<'a> {
    pub org: Option<&'a str>,
    pub repo: Option<&'a str>,
    pub file: Option<&'a str>,
    pub language: Option<&'a str>,
    /// A symbol kind: a token has none, so a lookup with a kind gets no
    /// token matches.
    pub kind: Option<&'a str>,
}

impl<'a> TokenFilters<'a> {
    /// The filters of `q`.
    pub fn of(q: &'a SymbolQuery) -> Self {
        Self {
            org: q.org.as_deref(),
            repo: q.repo.as_deref(),
            file: q.file.as_deref(),
            language: q.language.as_deref(),
            kind: q.kind.as_deref(),
        }
    }
}

/// The exact name a symbol pattern looks up, or `None` for a wildcard (or
/// an invalid pattern): only an exact name has a token fallback.
pub fn exact_name(pattern: &str) -> Option<String> {
    match parse_symbol_pattern(pattern) {
        Ok(SymbolPattern::Exact(s)) => Some(s),
        _ => None,
    }
}

/// The languages present in the `org`/`repo` scope with no symbols at all
/// there (summed over the repos in scope), as stored (lowercase), most
/// tokens first, then by name. The same rule as the MCP tools' no-symbols
/// hint, so the hint and the fallback agree.
pub fn languages_without_symbols(
    store: &dyn StoreRead,
    org: Option<&str>,
    repo: Option<&str>,
) -> Result<Vec<String>> {
    // language -> (symbols, tokens)
    let mut per: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for info in store.describe(org, repo)? {
        for (lang, li) in info.languages {
            let e = per.entry(lang).or_default();
            e.0 += li.symbols;
            e.1 += li.tokens;
        }
    }
    let mut out: Vec<(String, usize)> = per
        .into_iter()
        .filter(|(_, (syms, _))| *syms == 0)
        .map(|(l, (_, toks))| (l, toks))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(out.into_iter().map(|(l, _)| l).collect())
}

/// The languages a lookup searches, from [`fallback_languages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackLanguages {
    /// The exact name looked up.
    pub name: String,
    /// The languages without symbols to search, at most
    /// [`MAX_FALLBACK_LANGUAGES`] unless a `language` or `file` filter is
    /// given.
    pub languages: Vec<String>,
    /// Languages without symbols left out by the cap.
    pub skipped: usize,
}

/// Whether a lookup with this pattern and these filters gets a token
/// fallback at all: an exact name, no kind, and at least one language with
/// no symbols in scope (the requested one, if a language is given). The
/// no-symbol languages that apply, or `None`.
pub fn fallback_languages(
    store: &dyn StoreRead,
    pattern: &str,
    f: &TokenFilters<'_>,
) -> Result<Option<FallbackLanguages>> {
    if f.kind.is_some() {
        return Ok(None);
    }
    let Some(name) = exact_name(pattern) else {
        return Ok(None);
    };
    let mut langs = languages_without_symbols(store, f.org, f.repo)?;
    if let Some(want) = f.language {
        langs.retain(|l| l.eq_ignore_ascii_case(want));
    }
    if langs.is_empty() {
        return Ok(None);
    }
    // The cap bounds the per-language searches; a file filter reads one
    // file per repo whatever its language, so it needs none.
    let mut skipped = 0;
    if f.file.is_none() && langs.len() > MAX_FALLBACK_LANGUAGES {
        skipped = langs.len() - MAX_FALLBACK_LANGUAGES;
        langs.truncate(MAX_FALLBACK_LANGUAGES);
    }
    Ok(Some(FallbackLanguages {
        name,
        languages: langs,
        skipped,
    }))
}

/// Identifier tokens whose text is exactly the name of `pattern` (exact
/// case), in the languages in scope with no symbols, in the store's order
/// (org, repo, file, position), at most `limit` of them. `None` when the
/// fallback does not apply (a wildcard pattern, a `kind`, or no language
/// without symbols in scope); see [`fallback_languages`].
pub fn token_matches(
    store: &dyn StoreRead,
    pattern: &str,
    f: &TokenFilters<'_>,
    limit: usize,
) -> Result<Option<TokenMatches>> {
    let Some(FallbackLanguages {
        name,
        languages: langs,
        skipped,
    }) = fallback_languages(store, pattern, f)?
    else {
        return Ok(None);
    };
    let mut rows: Vec<TokenMatch> = Vec::new();
    match f.file {
        // `search` has no file filter: read the file's tokens in each repo
        // in scope (bounded by the file's size), and look up the file's
        // language only once a token matches.
        Some(path) => {
            for info in store.describe(f.org, f.repo)? {
                if !info.languages.keys().any(|l| langs.contains(l)) {
                    continue;
                }
                let Some(tokens) = store.file_tokens(&info.org, &info.repo, path)? else {
                    continue;
                };
                let mut hits = tokens
                    .into_iter()
                    .filter(|t| t.token_class == Some(TokenClass::Identifier) && t.name == name)
                    .peekable();
                let Some(first) = hits.peek() else {
                    continue;
                };
                let Some(lang) = file_language_of(store, first.id)? else {
                    continue;
                };
                if !langs.contains(&lang) {
                    continue;
                }
                for t in hits.take(limit.saturating_add(1).saturating_sub(rows.len())) {
                    rows.push(TokenMatch {
                        org: info.org.clone(),
                        repo: info.repo.clone(),
                        file: path.to_string(),
                        language: Some(lang.clone()),
                        text: t.name,
                        span: t.span,
                    });
                }
                if rows.len() > limit {
                    break;
                }
            }
        }
        // One search per language (a query takes one), each cut at
        // `limit + 1`; their files differ, so merging by (org, repo, file)
        // keeps the store's order within a file.
        None => {
            for lang in &langs {
                let mut q = Query::new(name.clone());
                q.class = Some(TokenClass::Identifier);
                q.grain = crate::Grain::Token;
                q.language = Some(lang.clone());
                q.org = f.org.map(str::to_string);
                q.repo = f.repo.map(str::to_string);
                q.limit = Some(limit.saturating_add(1));
                for h in store.search(&q)? {
                    rows.push(TokenMatch {
                        org: h.org,
                        repo: h.repo.unwrap_or_default(),
                        file: h.file.unwrap_or_default(),
                        language: h.language,
                        text: name.clone(),
                        span: h.span,
                    });
                }
            }
            rows.sort_by(|a, b| (&a.org, &a.repo, &a.file).cmp(&(&b.org, &b.repo, &b.file)));
        }
    }
    let truncated = rows.len() > limit || skipped > 0;
    rows.truncate(limit);
    Ok(Some(TokenMatches {
        items: rows,
        truncated,
        languages_skipped: skipped,
    }))
}

/// The stored language of the file holding token `id` (its nearest File
/// ancestor), `None` if it has none.
fn file_language_of(store: &dyn StoreRead, id: graph_core::NodeId) -> Result<Option<String>> {
    Ok(store
        .ancestors(id)?
        .into_iter()
        .find(|n| n.kind == NodeKind::File)
        .and_then(|n| n.language))
}

/// One distinct identifier of a file: its first occurrence and how many
/// times it occurs (every use counts, not only a declaration).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identifier {
    pub text: String,
    /// The first occurrence.
    pub span: Option<Span>,
    pub count: usize,
}

/// A page of [`identifier_outline`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentifierOutline {
    pub items: Vec<Identifier>,
    /// Distinct identifiers in the whole file.
    pub total: usize,
    /// Whether a page at `offset + items.len()` would be non-empty.
    pub has_more: bool,
}

/// The distinct identifier tokens of a file with no declared symbols, in
/// order of first occurrence, with occurrence counts, paged by
/// `offset`/`limit`. `None` when the file is not indexed or has at least
/// one symbol (its outline is its symbols).
pub fn identifier_outline(
    store: &dyn StoreRead,
    org: &str,
    repo: &str,
    path: &str,
    limit: usize,
    offset: usize,
) -> Result<Option<IdentifierOutline>> {
    let mut q = SymbolQuery::new("*");
    q.org = Some(org.to_string());
    q.repo = Some(repo.to_string());
    q.file = Some(path.to_string());
    q.limit = Some(1);
    if !store.search_symbols(&q)?.is_empty() {
        return Ok(None);
    }
    identifier_outline_of_symbolless(store, org, repo, path, limit, offset)
}

/// [`identifier_outline`] for a caller that already knows the file has no
/// symbols (it just listed them): skips that check. `None` when the file
/// is not indexed.
pub fn identifier_outline_of_symbolless(
    store: &dyn StoreRead,
    org: &str,
    repo: &str,
    path: &str,
    limit: usize,
    offset: usize,
) -> Result<Option<IdentifierOutline>> {
    let Some(tokens) = store.file_tokens(org, repo, path)? else {
        return Ok(None);
    };
    let mut all: Vec<Identifier> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for t in tokens {
        if t.token_class != Some(TokenClass::Identifier) {
            continue;
        }
        match at.get(&t.name) {
            Some(&i) => all[i].count += 1,
            None => {
                at.insert(t.name.clone(), all.len());
                all.push(Identifier {
                    text: t.name,
                    span: t.span,
                    count: 1,
                });
            }
        }
    }
    let total = all.len();
    let items: Vec<Identifier> = all.into_iter().skip(offset).take(limit).collect();
    let has_more = offset.saturating_add(items.len()) < total;
    Ok(Some(IdentifierOutline {
        items,
        total,
        has_more,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{open_store, Store};

    fn rust() -> Vec<Box<dyn graph_core::Extractor>> {
        vec![Box::new(TestRust)]
    }

    /// A minimal extractor for `.rs` that declares one function per
    /// `fn <name>`, so the tests need no language crate.
    struct TestRust;
    impl graph_core::Extractor for TestRust {
        fn language(&self) -> &str {
            "rust"
        }
        fn extensions(&self) -> &[&str] {
            &["rs"]
        }
        fn extract(&self, src: &str) -> graph_core::Extraction {
            let tokens = graph_core::tokenizer::tokenize(src);
            let mut symbols = Vec::new();
            for w in tokens.windows(2) {
                if w[0].text == "fn" {
                    symbols.push(graph_core::SymbolDecl {
                        name: w[1].text.clone(),
                        kind: graph_core::SymbolKind::Function,
                        lang_kind: Some("fn".into()),
                        span: graph_core::Span {
                            start: w[0].span.start,
                            end: w[1].span.end,
                            start_line: w[0].span.start_line,
                            start_col: w[0].span.start_col,
                            end_line: w[1].span.end_line,
                            end_col: w[1].span.end_col,
                        },
                        owner: None,
                    });
                }
            }
            graph_core::Extraction {
                tokens,
                symbols,
                has_errors: false,
            }
        }
    }

    fn store() -> (tempfile::TempDir, Box<dyn Store>) {
        let d = tempfile::tempdir().unwrap();
        let s = open_store(&d.path().join("g.redb"), rust()).unwrap();
        s.index_bytes("o", "a", "src/lib.rs", b"fn Point() {}\n", None)
            .unwrap();
        s.index_bytes("o", "a", "notes.txt", b"Point and Point, point\n", None)
            .unwrap();
        s.index_bytes("o", "a", "z.md", b"Point\n", None).unwrap();
        s.index_bytes("o", "b", "a.txt", b"x Point\n", None)
            .unwrap();
        (d, s)
    }

    #[test]
    fn exact_names_in_languages_without_symbols_only() {
        let (_d, s) = store();
        let m = token_matches(&*s, "Point", &TokenFilters::default(), 50)
            .unwrap()
            .unwrap();
        let at: Vec<(&str, &str, u32)> = m
            .items
            .iter()
            .map(|r| (r.repo.as_str(), r.file.as_str(), r.span.unwrap().start))
            .collect();
        // Store order (org, repo, file, position); never the rust file;
        // exact case (`point` is not `Point`).
        assert_eq!(
            at,
            [
                ("a", "notes.txt", 0),
                ("a", "notes.txt", 10),
                ("a", "z.md", 0),
                ("b", "a.txt", 2)
            ]
        );
        assert!(!m.truncated);
        assert!(m.items.iter().all(|r| r.text == "Point"));
        // The cap.
        let m = token_matches(&*s, "Point", &TokenFilters::default(), 2)
            .unwrap()
            .unwrap();
        assert_eq!(m.items.len(), 2);
        assert!(m.truncated);
        let m = token_matches(&*s, "Point", &TokenFilters::default(), 4)
            .unwrap()
            .unwrap();
        assert!(!m.truncated);
    }

    #[test]
    fn filters_and_when_the_fallback_does_not_apply() {
        let (_d, s) = store();
        let f = |org, repo, file, language, kind| TokenFilters {
            org,
            repo,
            file,
            language,
            kind,
        };
        let n = |f: TokenFilters<'_>| {
            token_matches(&*s, "Point", &f, 50)
                .unwrap()
                .map(|m| m.items.len())
        };
        assert_eq!(n(f(None, Some("b"), None, None, None)), Some(1));
        assert_eq!(n(f(None, None, None, Some("TXT"), None)), Some(3));
        assert_eq!(n(f(None, None, Some("notes.txt"), None, None)), Some(2));
        assert_eq!(
            n(f(Some("o"), Some("a"), Some("z.md"), None, None)),
            Some(1)
        );
        assert_eq!(n(f(None, None, Some("missing.txt"), None, None)), Some(0));
        // A language with symbols, or a kind, gets no fallback at all.
        assert_eq!(n(f(None, None, None, Some("rust"), None)), None);
        assert_eq!(n(f(None, None, Some("src/lib.rs"), None, None)), Some(0));
        assert_eq!(n(f(None, None, None, None, Some("function"))), None);
        // A wildcard gets none either; an escaped star is an exact name.
        assert!(token_matches(&*s, "Po*", &TokenFilters::default(), 50)
            .unwrap()
            .is_none());
        assert!(token_matches(&*s, "*oin*", &TokenFilters::default(), 50)
            .unwrap()
            .is_none());
        assert_eq!(exact_name("a\\*").as_deref(), Some("a*"));
        // The file filter's cap.
        let m = token_matches(
            &*s,
            "Point",
            &f(None, None, Some("notes.txt"), None, None),
            1,
        )
        .unwrap()
        .unwrap();
        assert_eq!((m.items.len(), m.truncated), (1, true));
    }

    /// The per-language searches are capped: the languages with the most
    /// tokens first (then by name), the rest counted as skipped; a
    /// `language` or `file` filter is not capped.
    #[test]
    fn at_most_max_fallback_languages_are_searched() {
        let d = tempfile::tempdir().unwrap();
        let s = open_store(&d.path().join("g.redb"), rust()).unwrap();
        let n = MAX_FALLBACK_LANGUAGES + 3;
        for i in 0..n {
            // Language `l00`..: `l00` has the most tokens, so the last
            // three by token count (`l16`, `l17`, `l18`) are skipped.
            let body = format!("Point {}\n", "x ".repeat(n - i));
            s.index_bytes("o", "a", &format!("f{i:02}.l{i:02}"), body.as_bytes(), None)
                .unwrap();
        }
        let ranked = languages_without_symbols(&*s, None, None).unwrap();
        assert_eq!(ranked.len(), n);
        assert_eq!(ranked[0], "l00");
        let m = token_matches(&*s, "Point", &TokenFilters::default(), 100)
            .unwrap()
            .unwrap();
        assert_eq!(m.items.len(), MAX_FALLBACK_LANGUAGES, "{m:?}");
        assert_eq!(m.languages_skipped, 3);
        assert!(m.truncated, "skipped languages truncate the answer");
        let langs: std::collections::BTreeSet<&str> = m
            .items
            .iter()
            .map(|r| r.language.as_deref().unwrap())
            .collect();
        assert!(!langs.contains("l16") && !langs.contains("l18") && langs.contains("l15"));
        // A language filter searches that language, skipped or not.
        let f = TokenFilters {
            language: Some("l18"),
            ..Default::default()
        };
        let m = token_matches(&*s, "Point", &f, 100).unwrap().unwrap();
        assert_eq!(
            (m.items.len(), m.languages_skipped, m.truncated),
            (1, 0, false)
        );
        // So does a file filter.
        let f = TokenFilters {
            file: Some("f18.l18"),
            ..Default::default()
        };
        let m = token_matches(&*s, "Point", &f, 100).unwrap().unwrap();
        assert_eq!((m.items.len(), m.languages_skipped), (1, 0));
    }

    /// The file filter gives the rows the unfiltered lookup gives for that
    /// file, and resolves the language without listing the repo's files.
    #[test]
    fn the_file_filter_equals_the_unfiltered_rows_of_that_file() {
        let (_d, s) = store();
        let all = token_matches(&*s, "Point", &TokenFilters::default(), 50)
            .unwrap()
            .unwrap();
        for path in ["notes.txt", "z.md", "a.txt"] {
            let f = TokenFilters {
                file: Some(path),
                ..Default::default()
            };
            let got = token_matches(&*s, "Point", &f, 50).unwrap().unwrap();
            let want: Vec<&TokenMatch> = all.items.iter().filter(|r| r.file == path).collect();
            assert_eq!(got.items.iter().collect::<Vec<_>>(), want, "{path}");
        }
    }

    /// Through a scoped view (ADR 0013 D5) the fallback sees only the
    /// visible repos: no rows, languages or outlines from the others.
    #[test]
    fn a_scoped_store_sees_only_its_repos() {
        let (_d, s) = store();
        let mut rules = crate::ScopeRules::default();
        rules.repos.insert(("o".into(), "b".into()));
        let view = s.scoped(crate::ReadScope::from_rules(rules));
        let m = token_matches(&*view, "Point", &TokenFilters::default(), 50)
            .unwrap()
            .unwrap();
        assert!(!m.items.is_empty());
        assert!(m.items.iter().all(|r| r.repo == "b"), "{m:?}");
        let f = TokenFilters {
            file: Some("notes.txt"),
            ..Default::default()
        };
        let m = token_matches(&*view, "Point", &f, 50).unwrap().unwrap();
        assert!(m.items.is_empty(), "{m:?}");
        // Naming the hidden repo is refused, as every read of it is.
        let f = TokenFilters {
            repo: Some("a"),
            ..Default::default()
        };
        assert!(matches!(
            token_matches(&*view, "Point", &f, 50),
            Err(StoreError::PermissionDenied { .. })
        ));
        assert!(identifier_outline(&*view, "o", "a", "notes.txt", 50, 0).is_err());
    }

    #[test]
    fn outline_of_a_file_without_symbols() {
        let (_d, s) = store();
        let o = identifier_outline(&*s, "o", "a", "notes.txt", 50, 0)
            .unwrap()
            .unwrap();
        let got: Vec<(&str, usize, u32)> = o
            .items
            .iter()
            .map(|i| (i.text.as_str(), i.count, i.span.unwrap().start))
            .collect();
        assert_eq!(got, [("Point", 2, 0), ("and", 1, 6), ("point", 1, 17)]);
        assert_eq!((o.total, o.has_more), (3, false));
        let o = identifier_outline(&*s, "o", "a", "notes.txt", 1, 1)
            .unwrap()
            .unwrap();
        assert_eq!(o.items[0].text, "and");
        assert!(o.has_more);
        let o = identifier_outline(&*s, "o", "a", "notes.txt", 5, 9)
            .unwrap()
            .unwrap();
        assert!(o.items.is_empty() && !o.has_more);
        // A file with symbols, or one not indexed, has no identifier outline.
        assert!(identifier_outline(&*s, "o", "a", "src/lib.rs", 50, 0)
            .unwrap()
            .is_none());
        assert!(identifier_outline(&*s, "o", "a", "nope.txt", 50, 0)
            .unwrap()
            .is_none());
    }
}
