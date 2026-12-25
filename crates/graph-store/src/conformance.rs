//! Reusable conformance suite for [`Store`] implementations: the store-level
//! behaviours every implementation must share (the redb store in every
//! configuration today; a `RemoteStore` later, ADR 0003 Q5).
//!
//! [`run_differential`] is the fixed-query *configuration equivalence*
//! harness: it seeds two stores with the same corpus, runs one query set
//! against both and requires identical results, so query-visible behaviour
//! provably does not depend on chunk size, cache size, thread count, memory
//! budget, compaction or a reopen. [`run_crash_rerun_differential`] extends
//! it to a batch that crashed mid-way and was re-run.
//!
//! Use: build a [`Harness`] per case with a factory, then call [`run_all`]:
//!
//! ```ignore
//! graph_store::conformance::run_all(&|| Harness {
//!     open: Box::new(move |ex| open_store(&path, ex)),
//!     exclusive: true,
//!     accepts_remote_prepared: false,
//!     guard: Some(Box::new(tempdir)),
//! });
//! ```
//! The factory is called once per case, so each case sees an empty database.
use crate::{
    BatchFile, Grain, IndexOptions, Query, Store, StoreError, StoreRead, SymbolQuery,
    ORIGIN_DIRECTORY,
};
use graph_core::tokenizer::tokenize;
use graph_core::{Extraction, Extractor, Node, NodeId, NodeKind, Span, SymbolDecl, SymbolKind};
use std::collections::{BTreeMap, HashSet};

#[path = "conformance_scoped.rs"]
mod scoped;
pub use scoped::{
    fixed_scopes, run_scoped_crash_rerun_differential, run_scoped_deleted_and_snapshot,
    run_scoped_differential, run_search_insertion_order, scoped_node_queries, scoped_queries,
    seed_scoped, seed_scoped_with, SCOPED_REPOS,
};

type Opened = Result<Box<dyn Store>, StoreError>;
type OpenFn = dyn Fn(Vec<Box<dyn Extractor>>) -> Opened;
type Case = fn(&Harness);

/// How to open the store under test.
pub struct Harness {
    /// Open the store over the harness's (initially empty) data with the given
    /// extractors registered. Every call opens the same underlying data.
    pub open: Box<OpenFn>,
    /// The backend allows one open handle at a time: a second concurrent
    /// `open` must fail with `StoreError::Locked`. Set false for a client
    /// backend (e.g. `RemoteStore`) where many handles are normal.
    pub exclusive: bool,
    /// The backend commits a [`PreparedFile::remote`](crate::PreparedFile::remote)
    /// file (ADR 0004 D2): true for a client backend that forwards the bytes
    /// to a server that parses them; false (the default) for the embedded
    /// store, which must reject it in that file's slot.
    pub accepts_remote_prepared: bool,
    /// Kept alive for the case's duration (e.g. a temp dir).
    pub guard: Option<Box<dyn std::any::Any>>,
}

/// Every case, by name.
pub const CASES: &[(&str, Case)] = &[
    ("ingest_replace_and_grains", ingest_replace_and_grains),
    ("method_and_class_grains", method_and_class_grains),
    ("filters_and_limit", filters_and_limit),
    ("symbol_search", symbol_search),
    ("unchanged_skip_and_reindex", unchanged_skip_and_reindex),
    ("prune", prune),
    ("describe_matches_scan", describe_matches_scan),
    ("invalid_span_slots", invalid_span_slots),
    (
        "extractor_panic_fails_its_file",
        extractor_panic_fails_its_file,
    ),
    (
        "invalid_symbol_spans_keep_tokens",
        invalid_symbol_spans_keep_tokens,
    ),
    ("extractor_notes_are_warnings", extractor_notes_are_warnings),
    ("reopen_persists", reopen_persists),
    ("snapshot_is_frozen", snapshot_is_frozen),
    ("locking", locking),
    ("batch_reindex_and_unchanged", batch_reindex_and_unchanged),
    (
        "failed_batch_leaves_consistent_state",
        failed_batch_leaves_consistent_state,
    ),
    ("snapshot_filtered_reads", snapshot_filtered_reads),
    ("symbol_language_filter", symbol_language_filter),
    ("describe_repo_filter", describe_repo_filter),
    ("describe_unknown_vs_empty", describe_unknown_vs_empty),
    ("delete_repo", delete_repo),
    ("delete_org", delete_org),
    ("delete_missing", delete_missing),
    ("default_origin", default_origin),
    ("order_and_limit_determinism", order_and_limit_determinism),
    ("prune_empty_keep", prune_empty_keep),
    ("nul_handling", nul_handling),
    ("batch_origin_refresh", batch_origin_refresh),
    ("traversal", traversal),
    ("vacuum_preserves_reads", vacuum_preserves_reads),
    ("claimed_extension_extractor", claimed_extension_extractor),
    ("prepared_matches_batch", prepared_matches_batch),
    (
        "prepared_counted_matches_uncounted",
        prepared_counted_matches_uncounted,
    ),
    ("prepare_skips_unchanged", prepare_skips_unchanged),
    ("prepare_with_snapshot", prepare_with_snapshot),
    ("prepared_rejections_in_order", prepared_rejections_in_order),
    (
        "prepared_changed_since_prepare",
        prepared_changed_since_prepare,
    ),
    (
        "prepared_changed_file_replaces",
        prepared_changed_file_replaces,
    ),
    ("prepared_duplicate_paths", prepared_duplicate_paths),
    ("remote_prepared_is_rejected", remote_prepared_is_rejected),
    ("backslash_paths", backslash_paths),
    ("prune_backslash_keep", prune_backslash_keep),
    ("owner_hint_class_grain", owner_hint_class_grain),
    ("owner_hint_sibling_files", owner_hint_sibling_files),
    (
        "extractor_gaps_name_a_missing_extractor",
        extractor_gaps_name_a_missing_extractor,
    ),
    ("scoped_extractor_gaps", scoped_extractor_gaps),
    ("space_usage_is_consistent", space_usage_is_consistent),
    ("encoded_files", encoded_files),
    (
        "encoding_hint_strict_and_binary",
        encoding_hint_strict_and_binary,
    ),
    ("batch_level_encoding_hint", batch_level_encoding_hint),
    ("encoding_exposure", encoding_exposure),
    ("hot_term_pages", hot_term_pages),
    ("name_positions", name_positions),
    ("case_insensitive_symbols", case_insensitive_symbols),
    ("sym_fold_follows_writes", sym_fold_follows_writes),
    ("infix_symbols", infix_symbols),
    ("infix_follows_writes", infix_follows_writes),
    ("file_keys_follow_writes", file_keys_follow_writes),
    (
        "many_candidates_keep_full_order",
        many_candidates_keep_full_order,
    ),
    ("symbol_pages_equal_slices", symbol_pages_equal_slices),
    ("indexed_revision_lifecycle", indexed_revision_lifecycle),
];

/// `infos` without `indexed_extractors_hash`: that hash is the parsing
/// binary's own (a server records its own whatever the client passes, and
/// records it for every `Index` run, ADR 0015 D3), so the differentials,
/// which also compare a server with an embedded store, compare everything
/// else. `indexed_revision_lifecycle` checks the hash itself.
pub fn portable(mut infos: Vec<crate::RepoInfo>) -> Vec<crate::RepoInfo> {
    for i in &mut infos {
        i.indexed_extractors_hash = None;
    }
    infos
}

/// `IndexOptions` that record `revision` / `hash` when the batch completes.
fn recording(revision: Option<&str>, hash: &str) -> IndexOptions {
    IndexOptions {
        indexed: Some(crate::IndexedRun {
            revision: revision.map(str::to_string),
            extractors_hash: hash.to_string(),
        }),
        ..Default::default()
    }
}

/// ADR 0015: a completed batch records its revision and extractors hash for
/// the repo; an interrupted one keeps the previous record; a batch without
/// a revision clears it; prune keeps it; delete (repo and org) removes it;
/// `describe` and `describe_by_scan` agree throughout. A client store sends
/// only the revision: the server records its own hash, so there the hash is
/// checked to be present and stable rather than equal to the one passed.
fn indexed_revision_lifecycle(h: &Harness) {
    let s = open(h);
    let remote = h.accepts_remote_prepared;
    let f = |p: &'static str, b: &'static [u8]| BatchFile {
        path: p,
        bytes: b,
        language: Some("text"),
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    };
    let row = |org: &str, repo: &str| {
        let d = s.describe(Some(org), Some(repo)).unwrap();
        assert_eq!(
            d,
            s.describe_by_scan(Some(org), Some(repo)).unwrap(),
            "catalog vs scan"
        );
        let i = d.first().expect("repo is described");
        assert!(!i.open_batch, "{i:?}");
        (
            i.indexed_revision.clone(),
            i.indexed_extractors_hash.clone(),
        )
    };
    // Nothing recorded before a recording run.
    s.index_batch("o", "plain", &[f("x.txt", b"x")], IndexOptions::default())
        .unwrap();
    if !remote {
        assert_eq!(row("o", "plain"), (None, None), "never recorded");
    }
    let r = s
        .index_batch(
            "o",
            "r",
            &[f("a.txt", b"foo"), f("b.txt", b"bar")],
            recording(Some("rev-a"), "h1"),
        )
        .unwrap();
    assert!(r.iter().all(|r| r.is_ok()), "{r:?}");
    let (rev, hash) = row("o", "r");
    assert_eq!(rev.as_deref(), Some("rev-a"));
    let hash = hash.expect("a hash is recorded");
    if !remote {
        assert_eq!(hash, "h1");
    }
    // An interrupted batch (a storage error part-way) keeps the record.
    let poisoned = [
        f("c.txt", b"baz"),
        BatchFile {
            path: "nul.txt",
            bytes: b"foo",
            language: Some("a\0b"),
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        },
    ];
    assert!(s
        .index_batch("o", "r", &poisoned, recording(Some("rev-b"), "h2"))
        .is_err());
    let d = s.describe(Some("o"), Some("r")).unwrap();
    assert_eq!(d[0].indexed_revision.as_deref(), Some("rev-a"), "kept");
    assert_eq!(d[0].indexed_extractors_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(d, s.describe_by_scan(Some("o"), Some("r")).unwrap());
    // All files unchanged still completes a run, and records it.
    s.index_batch(
        "o",
        "r",
        &[f("a.txt", b"foo")],
        recording(Some("rev-c"), "h1"),
    )
    .unwrap();
    assert_eq!(row("o", "r"), (Some("rev-c".into()), Some(hash.clone())));
    // A run without a revision clears it and still records the hash.
    s.index_batch("o", "r", &[f("a.txt", b"foo")], recording(None, "h3"))
        .unwrap();
    let (rev, h3) = row("o", "r");
    assert_eq!(rev, None, "cleared");
    assert_eq!(
        h3.as_deref(),
        Some(if remote { hash.as_str() } else { "h3" })
    );
    // A run with no files records too (the client sends just the header).
    s.index_prepared("o", "r", Vec::new(), recording(Some("rev-d"), "h1"))
        .unwrap();
    assert_eq!(row("o", "r"), (Some("rev-d".into()), Some(hash.clone())));
    if !remote {
        // An embedded batch that asks for no record leaves the row alone.
        s.index_batch("o", "r", &[f("a.txt", b"foo2")], IndexOptions::default())
            .unwrap();
        assert_eq!(row("o", "r").0.as_deref(), Some("rev-d"));
    }
    let now = row("o", "r");
    // Prune keeps it.
    let keep: HashSet<String> = ["a.txt".to_string()].into_iter().collect();
    s.prune_files("o", "r", &keep, false).unwrap();
    assert_eq!(row("o", "r"), now, "prune keeps the record");
    // Deleting one repo removes its record only; an org delete the rest.
    s.index_batch(
        "o",
        "r2",
        &[f("z.txt", b"z")],
        recording(Some("rev-z"), "h1"),
    )
    .unwrap();
    s.index_batch(
        "p",
        "q",
        &[f("q.txt", b"q")],
        recording(Some("rev-q"), "h1"),
    )
    .unwrap();
    s.delete_scope("o", Some("r"), false).unwrap();
    assert!(s.describe(Some("o"), Some("r")).unwrap().is_empty());
    assert_eq!(row("o", "r2").0.as_deref(), Some("rev-z"));
    // Re-creating the deleted repo starts without a record.
    s.index_batch("o", "r", &[f("a.txt", b"foo")], IndexOptions::default())
        .unwrap();
    if !remote {
        assert_eq!(row("o", "r"), (None, None), "the delete removed the row");
    }
    s.delete_scope("o", None, false).unwrap();
    assert!(s.describe(Some("o"), None).unwrap().is_empty());
    s.index_batch("o", "r2", &[f("z.txt", b"z")], IndexOptions::default())
        .unwrap();
    if !remote {
        assert_eq!(row("o", "r2"), (None, None), "the org delete removed it");
    }
    assert_eq!(
        row("p", "q").0.as_deref(),
        Some("rev-q"),
        "other orgs keep theirs"
    );
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// Run every case; `make` builds a fresh harness (empty data) per case.
pub fn run_all(make: &dyn Fn() -> Harness) {
    for (name, case) in CASES {
        eprintln!("conformance: {name}");
        let h = make();
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&h))) {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            panic!("conformance case `{name}` failed: {msg}");
        }
    }
}

const RUST: &str = "impl S {\n    fn a() { foo(); foo(); }\n    fn b() { foo(); }\n}\n";
const ZIG: &str = "pub fn main() void { foo(); }\n";

fn span_of(src: &str, needle: &str) -> Span {
    let start = src.find(needle).unwrap();
    let end = start + needle.len();
    let pos = |o: usize| {
        let b = &src[..o];
        (
            1 + b.matches('\n').count() as u32,
            1 + b.rsplit('\n').next().unwrap().chars().count() as u32,
        )
    };
    let ((sl, sc), (el, ec)) = (pos(start), pos(end));
    Span {
        start: start as u32,
        end: end as u32,
        start_line: sl,
        start_col: sc,
        end_line: el,
        end_col: ec,
    }
}

fn sym(name: &str, kind: SymbolKind, span: Span) -> SymbolDecl {
    SymbolDecl {
        owner: None,
        name: name.into(),
        kind,
        lang_kind: None,
        span,
    }
}

fn rust_extraction(src: &str) -> Extraction {
    Extraction {
        has_errors: false,
        symbols: vec![
            sym("S", SymbolKind::Type, span_of(src, src.trim_end())),
            sym(
                "a",
                SymbolKind::Method,
                span_of(src, "fn a() { foo(); foo(); }"),
            ),
            sym("b", SymbolKind::Method, span_of(src, "fn b() { foo(); }")),
        ],
        tokens: tokenize(src),
    }
}

fn plain(src: &str) -> Extraction {
    Extraction {
        has_errors: false,
        symbols: vec![],
        tokens: tokenize(src),
    }
}

fn open(h: &Harness) -> Box<dyn Store> {
    (h.open)(vec![]).expect("open store")
}

/// Two orgs: `o1/r1/lib.rs` (rust, symbols) and `o2/r2/main.zig` (no symbols).
fn seed(s: &dyn Store) {
    s.ingest_file("o1", "r1", "lib.rs", "rust", &rust_extraction(RUST))
        .unwrap();
    s.ingest_file("o2", "r2", "main.zig", "zig", &plain(ZIG))
        .unwrap();
}

fn counts(hits: &[crate::Hit]) -> Vec<usize> {
    hits.iter().map(|h| h.count).collect()
}

fn ingest_replace_and_grains(h: &Harness) {
    let s = open(h);
    seed(&*s);
    let mut q = Query::new("foo");
    assert_eq!(s.search(&q).unwrap().len(), 4, "token grain");
    let hits = s.search(&q).unwrap();
    assert_eq!(hits[0].symbol.as_deref(), Some("S::a"));
    let sp = hits[0].span.unwrap();
    assert_eq!(&RUST[sp.start as usize..sp.end as usize], "foo");

    q.grain = Grain::Symbol;
    q.symbol_kind = Some("method".into());
    let got: Vec<_> = s
        .search(&q)
        .unwrap()
        .iter()
        .map(|x| (x.symbol.clone(), x.count, x.no_symbols))
        .collect();
    assert_eq!(
        got,
        [
            (Some("S::a".into()), 2, false),
            (Some("S::b".into()), 1, false),
            (None, 1, true)
        ]
    );
    q.symbol_kind = None;
    q.grain = Grain::File;
    assert_eq!(counts(&s.search(&q).unwrap()), [3, 1]);
    q.grain = Grain::Repo;
    assert_eq!(counts(&s.search(&q).unwrap()), [3, 1]);
    q.grain = Grain::Org;
    assert_eq!(counts(&s.search(&q).unwrap()), [3, 1]);

    // Replace: same file, new content; no duplicates, old tokens gone.
    let before = (
        s.count_nodes(NodeKind::File).unwrap(),
        s.count_nodes(NodeKind::Symbol).unwrap(),
    );
    let st = s
        .ingest_file("o2", "r2", "main.zig", "zig", &plain("bar baz\n"))
        .unwrap();
    assert!(st.replaced);
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), before.0);
    assert_eq!(s.count_nodes(NodeKind::Symbol).unwrap(), before.1);
    q.grain = Grain::Token;
    assert_eq!(s.search(&q).unwrap().len(), 3);
    assert_eq!(s.search(&Query::new("bar")).unwrap().len(), 1);
    let toks = s.file_tokens("o2", "r2", "main.zig").unwrap().unwrap();
    assert_eq!(toks.len(), 2);
    assert!(s.file_tokens("o2", "r2", "nope.zig").unwrap().is_none());
    // get/parent: a token's parent chain is reachable.
    let t = &toks[0];
    let p = s.parent(t.id).unwrap().expect("token has a parent");
    assert_eq!(p.kind, NodeKind::File);
    assert!(s.get(t.id).unwrap().is_some());
}

/// Method and class grains: the nearest enclosing callable / type-or-impl,
/// with that symbol's full span; `symbol_kind` narrows further.
fn method_and_class_grains(h: &Harness) {
    const SRC: &str = "foo();\nstruct T { foo: u32 }\nimpl S {\n    fn a() { foo(); foo(); }\n    fn b() { foo(); }\n}\nfn free() { foo(); }\n";
    const JS: &str = "class C { m() { foo(); } }\n";
    let lk = |name: &str, kind: SymbolKind, lang_kind: &str, needle: &str| SymbolDecl {
        owner: None,
        name: name.into(),
        kind,
        lang_kind: Some(lang_kind.into()),
        span: span_of(SRC, needle),
    };
    let impl_src = "impl S {\n    fn a() { foo(); foo(); }\n    fn b() { foo(); }\n}";
    let rust = Extraction {
        has_errors: false,
        symbols: vec![
            lk("T", SymbolKind::Type, "struct", "struct T { foo: u32 }"),
            lk("S", SymbolKind::Other, "impl", impl_src),
            lk("a", SymbolKind::Method, "fn", "fn a() { foo(); foo(); }"),
            lk("b", SymbolKind::Method, "fn", "fn b() { foo(); }"),
            lk("free", SymbolKind::Function, "fn", "fn free() { foo(); }"),
        ],
        tokens: tokenize(SRC),
    };
    let js = Extraction {
        has_errors: false,
        symbols: vec![
            SymbolDecl {
                owner: None,
                name: "C".into(),
                kind: SymbolKind::Type,
                lang_kind: Some("class".into()),
                span: span_of(JS, JS.trim_end()),
            },
            SymbolDecl {
                owner: None,
                name: "m".into(),
                kind: SymbolKind::Method,
                lang_kind: Some("method".into()),
                span: span_of(JS, "m() { foo(); }"),
            },
        ],
        tokens: tokenize(JS),
    };
    let s = open(h);
    s.ingest_file("o1", "r1", "c.js", "javascript", &js)
        .unwrap();
    s.ingest_file("o1", "r1", "lib.rs", "rust", &rust).unwrap();
    s.ingest_file("o2", "r2", "main.zig", "zig", &plain(ZIG))
        .unwrap();
    // (file, symbol, count, lang_kind, no_symbols, no_matching_symbol)
    type Row = (String, Option<String>, usize, Option<String>, bool, bool);
    let rows = |q: &Query| -> Vec<Row> {
        let hits = s.search(q).unwrap();
        for h in &hits {
            assert_eq!(h.grain, q.grain);
        }
        hits.into_iter()
            .map(|h| {
                (
                    h.file.unwrap(),
                    h.symbol,
                    h.count,
                    h.lang_kind,
                    h.no_symbols,
                    h.no_matching_symbol,
                )
            })
            .collect()
    };
    let row = |file: &str, sym: Option<&str>, n: usize, lk: Option<&str>, ns: bool, nm: bool| {
        (
            file.to_string(),
            sym.map(str::to_string),
            n,
            lk.map(str::to_string),
            ns,
            nm,
        )
    };

    let mut q = Query::new("foo");
    q.grain = Grain::Method;
    assert_eq!(
        rows(&q),
        [
            row("c.js", Some("C::m"), 1, Some("method"), false, false),
            // module-level `foo()` and the struct field: no enclosing callable
            row("lib.rs", None, 2, None, false, true),
            row("lib.rs", Some("S::a"), 2, Some("fn"), false, false),
            row("lib.rs", Some("S::b"), 1, Some("fn"), false, false),
            row("lib.rs", Some("free"), 1, Some("fn"), false, false),
            row("main.zig", None, 1, None, true, false),
        ]
    );
    // The method's full span, byte and line/col.
    let a = &s.search(&q).unwrap()[2];
    let sp = a.span.unwrap();
    assert_eq!(
        &SRC[sp.start as usize..sp.end as usize],
        "fn a() { foo(); foo(); }"
    );
    assert_eq!(sp, span_of(SRC, "fn a() { foo(); foo(); }"));
    assert_eq!(
        (sp.start_line, sp.start_col, sp.end_line, sp.end_col),
        (4, 5, 4, 29)
    );

    q.grain = Grain::Class;
    assert_eq!(
        rows(&q),
        [
            row("c.js", Some("C"), 1, Some("class"), false, false),
            // module-level `foo()` and the one in `free`: no enclosing type
            row("lib.rs", None, 2, None, false, true),
            row("lib.rs", Some("T"), 1, Some("struct"), false, false),
            row("lib.rs", Some("S"), 3, Some("impl"), false, false),
            row("main.zig", None, 1, None, true, false),
        ]
    );
    let hits = s.search(&q).unwrap();
    let imp = &hits[3];
    assert_eq!(imp.symbol_kind, Some(SymbolKind::Other));
    assert_eq!(imp.span, Some(span_of(SRC, impl_src)));

    // `symbol_kind` narrows within the grain.
    q.symbol_kind = Some("struct".into());
    assert_eq!(
        rows(&q),
        [
            row("c.js", None, 1, None, false, true),
            row("lib.rs", None, 5, None, false, true),
            row("lib.rs", Some("T"), 1, Some("struct"), false, false),
            row("main.zig", None, 1, None, true, false),
        ]
    );
    q.grain = Grain::Method;
    q.symbol_kind = Some("function".into());
    assert_eq!(
        rows(&q),
        [
            row("c.js", None, 1, None, false, true),
            row("lib.rs", None, 5, None, false, true),
            row("lib.rs", Some("free"), 1, Some("fn"), false, false),
            row("main.zig", None, 1, None, true, false),
        ]
    );
    // Language filter still applies.
    q.symbol_kind = None;
    q.language = Some("javascript".into());
    assert_eq!(
        rows(&q),
        [row("c.js", Some("C::m"), 1, Some("method"), false, false)]
    );
}

fn filters_and_limit(h: &Harness) {
    let s = open(h);
    seed(&*s);
    let mut q = Query::new("foo");
    q.language = Some("rust".into());
    assert_eq!(s.search(&q).unwrap().len(), 3);
    q.language = Some("zig".into());
    q.org = Some("o2".into());
    assert_eq!(s.search(&q).unwrap().len(), 1);
    q.org = Some("o1".into());
    assert!(s.search(&q).unwrap().is_empty());
    let mut q = Query::new("foo");
    q.repo = Some("r1".into());
    assert_eq!(s.search(&q).unwrap().len(), 3);
    q.limit = Some(2);
    let l = s.search(&q).unwrap();
    assert_eq!(l.len(), 2);
    assert_eq!(
        l[0].symbol.as_deref(),
        Some("S::a"),
        "limit keeps the first rows"
    );
    let mut q = Query::new("foo");
    q.class = Some(graph_core::TokenClass::Keyword);
    assert!(s.search(&q).unwrap().is_empty());
    q.class = Some(graph_core::TokenClass::Identifier);
    assert_eq!(s.search(&q).unwrap().len(), 4);
}

fn symbol_search(h: &Harness) {
    let s = open(h);
    seed(&*s);
    let names = |q: &SymbolQuery| -> Vec<String> {
        s.search_symbols(q)
            .unwrap()
            .into_iter()
            .map(|x| x.qualified)
            .collect()
    };
    assert_eq!(names(&SymbolQuery::new("a")), ["S::a"]);
    assert_eq!(names(&SymbolQuery::new("*")), ["S", "S::a", "S::b"]);
    let mut q = SymbolQuery::new("*");
    q.kind = Some("method".into());
    assert_eq!(names(&q), ["S::a", "S::b"]);
    q.limit = Some(1);
    assert_eq!(names(&q), ["S::a"]);
    let mut q = SymbolQuery::new("*");
    q.file = Some("lib.rs".into());
    q.org = Some("o1".into());
    assert_eq!(names(&q).len(), 3);
    assert!(
        s.search_symbols(&SymbolQuery::new("")).is_err(),
        "empty pattern is ambiguous"
    );
    assert!(s
        .search_symbols(&SymbolQuery::new("nope"))
        .unwrap()
        .is_empty());
}

fn unchanged_skip_and_reindex(h: &Harness) {
    let s = open(h);
    let first = s.index_bytes("o", "r", "a.txt", b"foo bar", None).unwrap();
    assert!(!first.unchanged && !first.replaced && first.tokens > 0);
    let again = s.index_bytes("o", "r", "a.txt", b"foo bar", None).unwrap();
    assert!(again.unchanged && !again.replaced);
    assert_eq!((again.symbols, again.tokens), (0, 0));
    assert_eq!(again.file_id, first.file_id, "skipped file keeps its node");
    let forced = s
        .index_bytes_opts(
            "o",
            "r",
            "a.txt",
            b"foo bar",
            None,
            None,
            IndexOptions {
                reindex: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!forced.unchanged && forced.tokens == first.tokens);
    let changed = s.index_bytes("o", "r", "a.txt", b"foo baz", None).unwrap();
    assert!(!changed.unchanged && changed.replaced);
    assert_eq!(s.search(&Query::new("bar")).unwrap().len(), 0);
    assert_eq!(s.search(&Query::new("baz")).unwrap().len(), 1);
    // Rejections store nothing: a binary file (ADR 0007 C5), and invalid
    // UTF-8 under a strict `utf-8` hint (today's `NotUtf8`, ADR 0007 C8).
    assert!(matches!(
        s.index_bytes("o", "r", "bin", PNG, None),
        Err(StoreError::Binary(_))
    ));
    assert!(s.file_tokens("o", "r", "bin").unwrap().is_none());
    let strict_utf8 = IndexOptions {
        encoding: Some(encoding_rs::UTF_8),
        strict_encoding: true,
        ..Default::default()
    };
    assert!(matches!(
        s.index_bytes_opts("o", "r", "bad", b"a \xff b", None, None, strict_utf8),
        Err(StoreError::NotUtf8(_))
    ));
    assert!(s.file_tokens("o", "r", "bad").unwrap().is_none());
}

fn prune(h: &Harness) {
    let s = open(h);
    for p in ["keep.txt", "drop.txt"] {
        s.index_bytes_with_origin("o", "r", p, b"foo", None, Some(ORIGIN_DIRECTORY))
            .unwrap();
    }
    // An agent-supplied file (no directory origin) is never pruned.
    s.index_bytes("o", "r", "manual.txt", b"foo", None).unwrap();
    s.index_bytes_with_origin("o", "other", "x.txt", b"foo", None, Some(ORIGIN_DIRECTORY))
        .unwrap();
    let keep: HashSet<String> = ["keep.txt".to_string()].into();
    let dry = s.prune_files("o", "r", &keep, true).unwrap();
    assert_eq!(dry, ["drop.txt"]);
    assert!(
        s.file_tokens("o", "r", "drop.txt").unwrap().is_some(),
        "dry run changes nothing"
    );
    let done = s.prune_files("o", "r", &keep, false).unwrap();
    assert_eq!(done, ["drop.txt"]);
    assert!(s.file_tokens("o", "r", "drop.txt").unwrap().is_none());
    assert!(s.file_tokens("o", "r", "keep.txt").unwrap().is_some());
    assert!(s.file_tokens("o", "r", "manual.txt").unwrap().is_some());
    assert!(s.file_tokens("o", "other", "x.txt").unwrap().is_some());
    assert_eq!(s.search(&Query::new("foo")).unwrap().len(), 3);
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

fn describe_matches_scan(h: &Harness) {
    let s = open(h);
    let empty = s.describe(None, None).unwrap();
    assert!(empty.is_empty());
    seed(&*s);
    s.index_bytes("o1", "r1", "notes.md", b"# foo\nbar\n", None)
        .unwrap();
    for (o, r) in [
        (None, None),
        (Some("o1"), None),
        (Some("o1"), Some("r1")),
        (Some("o2"), Some("r2")),
        (Some("zz"), None),
    ] {
        assert_eq!(
            s.describe(o, r).unwrap(),
            s.describe_by_scan(o, r).unwrap(),
            "describe vs scan for {o:?}/{r:?}"
        );
    }
    let all = s.describe(None, None).unwrap();
    assert_eq!(all.len(), 2);
    let r1 = &all[0];
    assert_eq!(
        (r1.org.as_str(), r1.repo.as_str(), r1.files),
        ("o1", "r1", 2)
    );
    let rust = &r1.languages["rust"];
    assert_eq!((rust.files, rust.symbols), (1, 3));
    assert!(r1.kind_names(Some("rust")).contains("method"));
    // Still equal after a replace that changes the symbol set.
    s.ingest_file("o1", "r1", "lib.rs", "rust", &plain("zzz\n"))
        .unwrap();
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// Fails span validation on demand: language `conf-bad` yields a symbol and
/// a token whose start is after their end. The token is invalid too, so
/// dropping the symbols (#203) cannot save the file: it is rejected.
struct BadSpans;
impl Extractor for BadSpans {
    fn language(&self) -> &str {
        "conf-bad"
    }
    fn extract(&self, src: &str) -> Extraction {
        let s = span_of(src, src);
        let mut bad = s;
        bad.start = s.end + 1;
        Extraction {
            symbols: vec![sym("x", SymbolKind::Function, bad)],
            tokens: vec![graph_core::TokenDecl {
                text: src.into(),
                class: graph_core::TokenClass::Other,
                span: bad,
            }],
            has_errors: false,
        }
    }
}

/// Language `conf-overlap`: exact tokens plus two symbols that partially
/// overlap (the first and second halves of the source, sharing its middle
/// word), the shape of #203. Language `conf-tokens`: the same tokens and no
/// symbols, what a degraded `conf-overlap` file must store.
struct OverlapSpans;
impl Extractor for OverlapSpans {
    fn language(&self) -> &str {
        "conf-overlap"
    }
    fn version(&self) -> String {
        "conf-overlap-1".into()
    }
    fn extract(&self, src: &str) -> Extraction {
        let words: Vec<&str> = src.split_whitespace().collect();
        let mut symbols = Vec::new();
        if let (Some(first), Some(last)) = (words.first(), words.last()) {
            let mid = words.len() / 2;
            let head = span_of(src, first);
            let tail = span_of(src, last);
            let middle = src.find(words[mid]).unwrap_or(0);
            let middle_end = middle + words[mid].len();
            let left = span_of(src, &src[head.start as usize..middle_end]);
            let right = span_of(src, &src[middle..tail.end as usize]);
            symbols.push(sym("left", SymbolKind::Function, left));
            symbols.push(sym("right", SymbolKind::Function, right));
        }
        Extraction {
            symbols,
            tokens: tokenize(src),
            has_errors: false,
        }
    }
}

struct TokensOnly;
impl Extractor for TokensOnly {
    fn language(&self) -> &str {
        "conf-tokens"
    }
    fn extract(&self, src: &str) -> Extraction {
        plain(src)
    }
}

/// The extractors [`run_invalid_symbol_span_differential`] needs: open both
/// of its stores with these registered.
pub fn invalid_symbol_span_extractors() -> Vec<Box<dyn Extractor>> {
    vec![Box::new(OverlapSpans), Box::new(TokensOnly)]
}

/// Source whose `conf-overlap` symbols partially overlap: `left` covers
/// `alpha beta gamma`, `right` covers `gamma delta epsilon`.
const OVERLAP_SRC: &[u8] = b"alpha beta gamma delta epsilon\n";

/// #203: a file whose symbols fail span validation is stored with its
/// tokens and no symbols, on every write path, with a warning naming the
/// extractor and the span; it answers every query like the same tokens
/// stored with no symbols at all.
fn invalid_symbol_spans_keep_tokens(h: &Harness) {
    let s = (h.open)(invalid_symbol_span_extractors()).expect("open store");
    let warned = |st: &crate::IngestStats| {
        let w = st.span_warning.as_deref().expect("a span warning");
        assert!(w.contains("conf-overlap-1"), "names the extractor: {w}");
        assert!(w.contains("partially overlap"), "names the span: {w}");
        assert!(!st.unchanged);
        assert_eq!((st.symbols, st.tokens), (0, 5), "{st:?}");
    };
    let f = |p, l| BatchFile {
        path: p,
        bytes: OVERLAP_SRC,
        language: Some(l),
        origin: None,
        ..Default::default()
    };
    let d = IndexOptions::default();
    // index_batch, next to a clean file, and the clean reference repo.
    let out = s
        .index_batch(
            "o",
            "r",
            &[f("ok.txt", "text"), f("bad.ov", "conf-overlap")],
            d.clone(),
        )
        .unwrap();
    assert!(out[0].as_ref().unwrap().span_warning.is_none());
    warned(out[1].as_ref().expect("degraded, not rejected"));
    let refs = s
        .index_batch("o", "ref", &[f("bad.ov", "conf-tokens")], d.clone())
        .unwrap();
    assert!(refs[0].as_ref().unwrap().span_warning.is_none());
    // prepare + index_prepared, and the single-file path.
    let p = s
        .prepare("o", "p", &f("bad.ov", "conf-overlap"), d.clone())
        .unwrap();
    warned(
        s.index_prepared("o", "p", vec![p], d.clone()).unwrap()[0]
            .as_ref()
            .unwrap(),
    );
    warned(
        &s.index_bytes("o", "solo", "bad.ov", OVERLAP_SRC, Some("conf-overlap"))
            .unwrap(),
    );
    // Unchanged on re-index: no warning (nothing was extracted).
    let again = s
        .index_batch("o", "r", &[f("bad.ov", "conf-overlap")], d.clone())
        .unwrap();
    let again = again[0].as_ref().unwrap();
    assert!(again.unchanged && again.span_warning.is_none(), "{again:?}");
    // A reindex extracts again and warns again.
    let re = IndexOptions {
        reindex: true,
        ..Default::default()
    };
    warned(
        s.index_batch("o", "r", &[f("bad.ov", "conf-overlap")], re)
            .unwrap()[0]
            .as_ref()
            .unwrap(),
    );
    // Stored like the tokens-only reference, and no symbol at all.
    let toks = |repo| s.file_tokens("o", repo, "bad.ov").unwrap().unwrap();
    let texts = |v: Vec<Node>| v.into_iter().map(|n| (n.name, n.span)).collect::<Vec<_>>();
    for repo in ["r", "p", "solo"] {
        assert_eq!(texts(toks(repo)), texts(toks("ref")), "{repo}");
    }
    assert!(s.search_symbols(&SymbolQuery::new("*")).unwrap().is_empty());
    for grain in [Grain::Token, Grain::Symbol, Grain::File] {
        let hits = |repo: &str| {
            let mut q = Query::new("gamma");
            q.grain = grain;
            q.repo = Some(repo.into());
            s.search(&q)
                .unwrap()
                .into_iter()
                .filter(|h| h.file.as_deref() != Some("ok.txt"))
                .map(|mut h| {
                    h.repo = None;
                    h.language = None;
                    h
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(hits("r"), hits("ref"), "{grain:?}");
        assert_eq!(hits("r").len(), 1, "{grain:?}");
    }
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// Language `conf-noted`: tokens only, with a note that it degraded the
/// file itself, as the Rust extractor does on input nested too deep (#245).
struct NotedTokens;
impl Extractor for NotedTokens {
    fn language(&self) -> &str {
        "conf-noted"
    }
    fn version(&self) -> String {
        "conf-noted-1".into()
    }
    fn extract(&self, src: &str) -> Extraction {
        plain(src)
    }
    fn extract_noted(&self, src: &str) -> (Extraction, Option<String>) {
        (plain(src), Some("skipped parsing: too deep".into()))
    }
}

/// #245: an extractor's own degradation note is reported as the file's
/// warning on every write path, naming the extractor; the file keeps its
/// tokens, and an unchanged re-index (nothing extracted) does not warn.
fn extractor_notes_are_warnings(h: &Harness) {
    let s = (h.open)(vec![Box::new(NotedTokens)]).expect("open store");
    let warned = |st: &crate::IngestStats| {
        let w = st.span_warning.as_deref().expect("a warning");
        assert!(w.contains("conf-noted-1"), "names the extractor: {w}");
        assert!(w.contains("skipped parsing: too deep"), "the note: {w}");
        assert_eq!((st.symbols, st.tokens), (0, 5), "{st:?}");
    };
    let f = |p| BatchFile {
        path: p,
        bytes: OVERLAP_SRC,
        language: Some("conf-noted"),
        origin: None,
        ..Default::default()
    };
    let d = IndexOptions::default();
    warned(
        s.index_batch("o", "r", &[f("a.n")], d.clone()).unwrap()[0]
            .as_ref()
            .unwrap(),
    );
    let p = s.prepare("o", "p", &f("a.n"), d.clone()).unwrap();
    warned(
        s.index_prepared("o", "p", vec![p], d.clone()).unwrap()[0]
            .as_ref()
            .unwrap(),
    );
    warned(
        &s.index_bytes("o", "solo", "a.n", OVERLAP_SRC, Some("conf-noted"))
            .unwrap(),
    );
    let again = s.index_batch("o", "r", &[f("a.n")], d.clone()).unwrap();
    let again = again[0].as_ref().unwrap();
    assert!(again.unchanged && again.span_warning.is_none(), "{again:?}");
    let toks = s.file_tokens("o", "r", "a.n").unwrap().unwrap();
    assert_eq!(toks.len(), 5);
}

/// [`run_differential`] over two stores that also hold #203's degraded
/// files (written through `index_batch`, `prepare` and `index_bytes`), so
/// the fallback is shown not to depend on configuration or backend. Open
/// both stores with [`invalid_symbol_span_extractors`] registered.
pub fn run_invalid_symbol_span_differential(a: &dyn Store, b: &dyn Store) {
    let d = IndexOptions::default();
    for s in [a, b] {
        let f = |p| BatchFile {
            path: p,
            bytes: OVERLAP_SRC,
            language: Some("conf-overlap"),
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        };
        let out = s
            .index_batch("o1", "r1", &[f("a.ov"), f("b.ov")], d.clone())
            .unwrap();
        assert!(out
            .iter()
            .all(|r| r.as_ref().unwrap().span_warning.is_some()));
        let p = s.prepare("o1", "r1", &f("c.ov"), d.clone()).unwrap();
        assert!(s.index_prepared("o1", "r1", vec![p], d.clone()).unwrap()[0]
            .as_ref()
            .unwrap()
            .span_warning
            .is_some());
        s.index_bytes("o1", "r2", "d.ov", OVERLAP_SRC, Some("conf-overlap"))
            .unwrap();
    }
    for text in ["alpha", "gamma", "epsilon"] {
        for grain in [
            Grain::Token,
            Grain::Symbol,
            Grain::Method,
            Grain::File,
            Grain::Repo,
        ] {
            let mut q = Query::new(text);
            q.grain = grain;
            assert_eq!(
                a.search(&q).unwrap(),
                b.search(&q).unwrap(),
                "{text}/{grain:?}"
            );
        }
    }
    run_differential(a, b);
}

/// What [`PanicsOn`] panics with.
pub const EXTRACTOR_PANIC_MESSAGE: &str = "conformance: extractor panic";

/// Language `conf-panic` (extension `.panic`): plain tokens, except that it
/// panics on a source containing `PANIC`, and on any source at all while
/// its switch is on (the commit-time extraction case).
struct PanicsOn(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Extractor for PanicsOn {
    fn language(&self) -> &str {
        "conf-panic"
    }
    fn extensions(&self) -> &[&str] {
        &["panic"]
    }
    fn version(&self) -> String {
        "conf-panic-1".into()
    }
    fn extract(&self, src: &str) -> Extraction {
        if src.contains("PANIC") || self.0.load(std::sync::atomic::Ordering::SeqCst) {
            panic!("{}", EXTRACTOR_PANIC_MESSAGE);
        }
        plain(src)
    }
}

/// The extractors [`run_extractor_panic_differential`] needs (and a server
/// test indexing a file whose extractor panics): language `conf-panic`,
/// extension `.panic`, which panics on any source containing `PANIC`.
pub fn panicking_extractors() -> Vec<Box<dyn Extractor>> {
    vec![Box::new(PanicsOn(Default::default()))]
}

/// The batch [`run_extractor_panic_differential`] indexes: four files, the
/// second and fourth of which panic their extractor.
pub fn extractor_panic_batch() -> Vec<(String, Vec<u8>)> {
    [
        ("a.panic", "alpha beta"),
        ("b.panic", "PANIC here"),
        ("c.panic", "gamma delta"),
        ("d.panic", "and PANIC again"),
    ]
    .iter()
    .map(|(p, s)| (p.to_string(), s.as_bytes().to_vec()))
    .collect()
}

/// Issue #443 (#82): a file whose extractor panics fails alone, on every
/// write path, with the same per-file refusal (`extractor_panic_refusal`):
/// the batch, a prepared commit, one whose extraction happens at commit
/// time, and the single-file `index_bytes`. The other files are stored, a
/// stored copy of the failing file is left as it was, and the store stays
/// consistent. Against a server this is the Raft apply containing it.
fn extractor_panic_fails_its_file(h: &Harness) {
    let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = (h.open)(vec![Box::new(PanicsOn(std::sync::Arc::clone(&armed)))]).expect("open");
    let d = IndexOptions::default();
    let reason = format!("extractor panicked: {EXTRACTOR_PANIC_MESSAGE}");
    let panicked = |r: &Result<crate::IngestStats, StoreError>, path: &str| match r {
        Err(e) => {
            assert_eq!(
                crate::extractor_panic_reason(e, path),
                Some(reason.as_str()),
                "{e}"
            );
            assert!(e.to_string().contains(&format!("`{path}`")), "{e}");
        }
        Ok(st) => panic!("{path}: stored {st:?}"),
    };
    s.index_bytes("o", "r", "old.panic", b"old text", None)
        .unwrap();
    let batch = extractor_panic_batch();
    let mut files: Vec<BatchFile<'_>> = batch
        .iter()
        .map(|(p, b)| BatchFile {
            path: p,
            bytes: b,
            ..Default::default()
        })
        .collect();
    files.push(BatchFile {
        path: "old.panic",
        bytes: b"PANIC now",
        ..Default::default()
    });
    // A hostile path that contains the refusal's own marker.
    files.push(BatchFile {
        path: "x`: extractor panicked: y.panic",
        bytes: b"PANIC too",
        ..Default::default()
    });
    let out = s.index_batch("o", "r", &files, d.clone()).unwrap();
    assert_eq!(out.len(), 6, "one outcome per input, in order");
    for i in [0, 2] {
        assert!(out[i].is_ok(), "{i}: {:?}", out[i]);
    }
    for i in [1, 3, 4, 5] {
        panicked(&out[i], files[i].path);
    }
    // The same through prepare + commit, into another repo.
    let p = prepare_all(&*s, "p", &files, d.clone());
    let prepared = s.index_prepared("o", "p", p, d.clone()).unwrap();
    assert_eq!(
        out.iter().map(stats_proj).collect::<Vec<_>>(),
        prepared.iter().map(stats_proj).collect::<Vec<_>>(),
        "prepared and batch agree, failures included"
    );
    for repo in ["r", "p"] {
        for ok in ["a.panic", "c.panic"] {
            assert!(s.file_tokens("o", repo, ok).unwrap().is_some(), "{ok}");
        }
        for bad in ["b.panic", "d.panic"] {
            assert!(s.file_tokens("o", repo, bad).unwrap().is_none(), "{bad}");
        }
    }
    let old = s.file_tokens("o", "r", "old.panic").unwrap().unwrap();
    assert_eq!(old[0].name, "old", "a failing re-index left the old copy");
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 5);
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
    // Prepared unchanged, changed by commit time, so extracted inside the
    // commit, where the extractor now panics: the same refusal.
    let p = prepare_all(&*s, "r", &[bf_lang("a.panic", b"alpha beta")], d.clone());
    s.index_bytes("o", "r", "a.panic", b"alpha CHANGED", None)
        .unwrap();
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let out = s.index_prepared("o", "r", p, d.clone()).unwrap();
    panicked(&out[0], "a.panic");
    // The single-file path answers it as its error.
    let e = s
        .index_bytes("o", "r", "solo.panic", b"x", None)
        .unwrap_err();
    assert_eq!(
        crate::extractor_panic_reason(&e, "solo.panic"),
        Some(reason.as_str())
    );
    armed.store(false, std::sync::atomic::Ordering::SeqCst);
    let toks = s.file_tokens("o", "r", "a.panic").unwrap().unwrap();
    assert_eq!(toks[1].name, "CHANGED", "the commit-time failure kept it");
    assert!(s.file_tokens("o", "r", "solo.panic").unwrap().is_none());
    // Every write still works afterwards.
    s.index_bytes("o", "r", "after.panic", b"fine", None)
        .unwrap();
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

fn bf_lang<'a>(path: &'a str, bytes: &'a [u8]) -> BatchFile<'a> {
    BatchFile {
        path,
        bytes,
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    }
}

/// Issue #443: two stores opened with [`panicking_extractors`] (an embedded
/// store and a server, say) index [`extractor_panic_batch`] identically:
/// the same per-file outcomes, refusals included, and the same answers.
pub fn run_extractor_panic_differential(a: &dyn Store, b: &dyn Store) {
    let batch = extractor_panic_batch();
    let files: Vec<BatchFile<'_>> = batch.iter().map(|(p, b)| bf_lang(p, b)).collect();
    let mut outs = Vec::new();
    for s in [a, b] {
        let out = s
            .index_batch("o", "r", &files, IndexOptions::default())
            .unwrap();
        let out: Vec<String> = out.iter().map(stats_proj).collect();
        let fails = out.iter().filter(|o| o.starts_with("Err(")).count();
        assert_eq!(fails, 2, "{out:?}");
        outs.push(out);
    }
    assert_eq!(outs[0], outs[1]);
    run_differential(a, b);
}

fn invalid_span_slots(h: &Harness) {
    let s = (h.open)(vec![Box::new(BadSpans)]).expect("open store");
    s.index_bytes("o", "r", "old.c", b"old text", Some("text"))
        .unwrap();
    let f = |p, b: &'static [u8], l| BatchFile {
        path: p,
        bytes: b,
        language: Some(l),
        origin: None,
        ..Default::default()
    };
    let files = [
        f("ok1.c", b"xxxx", "text"),
        f("bad.c", b"bad", "conf-bad"),
        f("old.c", b"bad again", "conf-bad"),
        f("ok2.c", b"yyyy", "text"),
    ];
    let out = s
        .index_batch("o", "r", &files, IndexOptions::default())
        .unwrap();
    assert_eq!(out.len(), 4, "one outcome per input, in order");
    assert!(out[0].is_ok() && out[3].is_ok());
    for i in [1, 2] {
        match &out[i] {
            Err(StoreError::InvalidSpan(m)) => {
                assert!(m.contains(files[i].path), "message names the path: {m}")
            }
            other => panic!("slot {i}: expected InvalidSpan, got {other:?}"),
        }
    }
    assert!(s.file_tokens("o", "r", "ok1.c").unwrap().is_some());
    assert!(s.file_tokens("o", "r", "ok2.c").unwrap().is_some());
    assert!(
        s.file_tokens("o", "r", "bad.c").unwrap().is_none(),
        "failed file not stored"
    );
    let old = s.file_tokens("o", "r", "old.c").unwrap().unwrap();
    assert_eq!(old.len(), 2, "failing re-index left the old version intact");
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 3);
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
    // The single-file path hard-fails instead.
    assert!(matches!(
        s.index_bytes("o", "r", "solo.c", b"bad", Some("conf-bad")),
        Err(StoreError::InvalidSpan(_))
    ));
    assert!(s.file_tokens("o", "r", "solo.c").unwrap().is_none());
}

fn reopen_persists(h: &Harness) {
    let s = open(h);
    seed(&*s);
    drop(s);
    let s = open(h);
    assert_eq!(s.search(&Query::new("foo")).unwrap().len(), 4);
    assert_eq!(s.describe(None, None).unwrap().len(), 2);
}

fn snapshot_is_frozen(h: &Harness) {
    let s = open(h);
    seed(&*s);
    let old_toks = s.file_tokens("o2", "r2", "main.zig").unwrap().unwrap();
    let old_id = old_toks[0].id;
    let syms_before = s.search_symbols(&SymbolQuery::new("*")).unwrap();
    let snap = s.snapshot().unwrap();
    s.index_bytes("o3", "r3", "new.txt", b"foo", None).unwrap();
    s.ingest_file("o2", "r2", "main.zig", "zig", &plain("gone\n"))
        .unwrap();
    s.ingest_file("o1", "r1", "lib.rs", "rust", &plain("zzz\n"))
        .unwrap();
    // Through the snapshot: exactly the state before the writes.
    assert!(snap.search(&Query::new("gone")).unwrap().is_empty());
    let mut zig = Query::new("foo");
    zig.language = Some("zig".into());
    assert_eq!(snap.search(&zig).unwrap().len(), 1, "zig foo still present");
    assert_eq!(snap.search(&Query::new("foo")).unwrap().len(), 4);
    let toks = snap.file_tokens("o2", "r2", "main.zig").unwrap().unwrap();
    assert_eq!(toks, old_toks, "file_tokens returns the old tokens");
    assert_eq!(snap.count_nodes(NodeKind::File).unwrap(), 2);
    assert_eq!(
        snap.search_symbols(&SymbolQuery::new("*")).unwrap(),
        syms_before
    );
    assert_eq!(snap.get(old_id).unwrap().unwrap(), old_toks[0]);
    assert_eq!(snap.parent(old_id).unwrap().unwrap().kind, NodeKind::File);
    assert!(snap.file_tokens("o3", "r3", "new.txt").unwrap().is_none());
    let d = snap.describe(None, None).unwrap();
    assert_eq!(d.len(), 2);
    assert!(d.iter().all(|r| r.org != "o3"), "new org not visible");
    assert_eq!(d, snap.describe_by_scan(None, None).unwrap());
    // Live store sees the writes.
    assert_eq!(s.describe(None, None).unwrap().len(), 3);
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 3);
    drop(snap);
    let fresh = s.snapshot().unwrap();
    assert_eq!(fresh.search(&Query::new("gone")).unwrap().len(), 1);
}

fn locking(h: &Harness) {
    if !h.exclusive {
        return;
    }
    let first = open(h);
    match (h.open)(vec![]) {
        Err(StoreError::Locked(_)) => {}
        Err(e) => panic!("expected Locked, got {e}"),
        Ok(_) => panic!("second concurrent open must fail with Locked"),
    }
    drop(first);
    assert!(
        (h.open)(vec![]).is_ok(),
        "open succeeds once the holder is gone"
    );
}

fn bf<'a>(path: &'a str, bytes: &'a [u8]) -> BatchFile<'a> {
    BatchFile {
        path,
        bytes,
        language: Some("text"),
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    }
}

/// Whatever the chunking: after a batch that fails with a storage error,
/// whatever is stored is complete and consistent, and a re-run stores the
/// rest and skips what is stored.
fn failed_batch_leaves_consistent_state(h: &Harness) {
    let s = open(h);
    let bad = BatchFile {
        path: "nul.txt",
        bytes: b"foo bar",
        language: Some("a\0b"), // NUL in the language: a whole-batch error
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    };
    let names = ["a.txt", "b.txt", "c.txt"];
    let bytes: [&[u8]; 3] = [b"foo bar", b"foo baz", b"foo qux"];
    let mut files: Vec<BatchFile<'_>> = vec![bf(names[0], bytes[0]), bf(names[1], bytes[1])];
    files.push(bad);
    files.push(bf(names[2], bytes[2]));
    assert!(s
        .index_batch("o", "r", &files, IndexOptions::default())
        .is_err());
    // Stored files are whole and the catalog agrees with a full scan.
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
    let mut stored = Vec::new();
    for (i, n) in names.iter().enumerate() {
        if let Some(toks) = s.file_tokens("o", "r", n).unwrap() {
            assert_eq!(toks.len(), 2, "{n} is complete, never partial");
            assert_eq!(toks[0].name, "foo");
            let _ = i;
            stored.push(*n);
        }
    }
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), stored.len());
    assert!(!stored.contains(&"c.txt"), "later files are never reached");
    // Re-run without the bad file: stored files are skipped, the rest stored.
    let rerun: Vec<BatchFile<'_>> = names.iter().zip(bytes).map(|(n, b)| bf(n, b)).collect();
    let out = s
        .index_batch("o", "r", &rerun, IndexOptions::default())
        .unwrap();
    for (n, r) in names.iter().zip(&out) {
        assert_eq!(
            r.as_ref().unwrap().unchanged,
            stored.contains(n),
            "{n}: skipped iff already stored"
        );
    }
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 3);
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

fn batch_reindex_and_unchanged(h: &Harness) {
    let s = open(h);
    let files = [bf("a.txt", b"foo bar"), bf("b.txt", b"foo baz")];
    let ok = |r: &Result<crate::IngestStats, StoreError>| r.as_ref().unwrap().clone();
    let first = s
        .index_batch("o", "r", &files, IndexOptions::default())
        .unwrap();
    assert!(first.iter().all(|r| !ok(r).unchanged && !ok(r).replaced));
    let again = s
        .index_batch("o", "r", &files, IndexOptions::default())
        .unwrap();
    for (a, f) in again.iter().zip(&first) {
        let (a, f) = (ok(a), ok(f));
        assert!(a.unchanged && !a.replaced);
        assert_eq!((a.symbols, a.tokens), (0, 0));
        assert_eq!(a.file_id, f.file_id, "skipped file keeps its node");
    }
    let forced = s
        .index_batch(
            "o",
            "r",
            &files,
            IndexOptions {
                reindex: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(forced.iter().all(|r| !ok(r).unchanged && ok(r).replaced));
    // Mixed: one changed, one unchanged.
    let mixed = [bf("a.txt", b"foo CHANGED"), bf("b.txt", b"foo baz")];
    let out = s
        .index_batch("o", "r", &mixed, IndexOptions::default())
        .unwrap();
    assert!(!ok(&out[0]).unchanged && ok(&out[0]).replaced);
    assert!(ok(&out[1]).unchanged);
    assert_eq!(s.search(&Query::new("bar")).unwrap().len(), 0);
    assert_eq!(s.search(&Query::new("CHANGED")).unwrap().len(), 1);
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 2);
    // An empty batch is a no-op.
    assert!(s
        .index_batch("o", "r", &[], IndexOptions::default())
        .unwrap()
        .is_empty());
}

/// Every filtered read, rendered as one string so two read views compare
/// exactly (a dropped filter changes the string).
fn filtered_probe<R: crate::StoreRead + ?Sized>(r: &R) -> String {
    let mut out = String::new();
    let mut add = |label: &str, v: String| out.push_str(&format!("{label}: {v}\n"));
    let mut qs = Vec::new();
    for grain in [Grain::Token, Grain::Symbol, Grain::File] {
        let mut q = Query::new("foo");
        q.grain = grain;
        qs.push(q.clone());
        q.org = Some("o1".into());
        qs.push(q.clone());
        q.repo = Some("r1".into());
        qs.push(q.clone());
        q.repo = Some("r2".into());
        qs.push(q.clone());
        q.org = None;
        q.repo = None;
        q.class = Some(graph_core::TokenClass::Identifier);
        qs.push(q.clone());
        q.class = Some(graph_core::TokenClass::Keyword);
        qs.push(q.clone());
        q.class = None;
        q.symbol_kind = Some("method".into());
        qs.push(q.clone());
        q.symbol_kind = Some("type".into());
        qs.push(q);
    }
    for q in &qs {
        add(&format!("{q:?}"), format!("{:?}", r.search(q).unwrap()));
    }
    let mut sqs = Vec::new();
    for lang in [None, Some("rust"), Some("zig")] {
        for file in [None, Some("lib.rs"), Some("main.zig")] {
            for limit in [None, Some(1)] {
                let mut q = SymbolQuery::new("*");
                q.language = lang.map(Into::into);
                q.file = file.map(Into::into);
                q.limit = limit;
                sqs.push(q);
            }
        }
    }
    for q in &sqs {
        add(
            &format!("{q:?}"),
            format!("{:?}", r.search_symbols(q).unwrap()),
        );
    }
    for (o, rp) in [
        (None, None),
        (Some("o1"), None),
        (Some("o1"), Some("r1")),
        (None, Some("r2")),
        (Some("o2"), Some("r1")),
    ] {
        let d = r.describe(o, rp).unwrap();
        assert_eq!(d, r.describe_by_scan(o, rp).unwrap(), "describe vs scan");
        add(&format!("describe {o:?}/{rp:?}"), format!("{d:?}"));
    }
    out
}

/// The reads not covered by `snapshot_is_frozen`: count_nodes for every kind,
/// filtered search and the symbol-kind filter, through a snapshot after
/// writes.
fn snapshot_filtered_reads(h: &Harness) {
    let s = open(h);
    seed(&*s);
    let snap = s.snapshot().unwrap();
    let before = filtered_probe(&*s);
    assert_eq!(
        filtered_probe(&*snap),
        before,
        "snapshot == live, no writes"
    );
    s.ingest_file("o1", "r1", "lib.rs", "rust", &plain("zzz\n"))
        .unwrap();
    s.index_bytes("o3", "r3", "new.txt", b"foo", None).unwrap();
    assert_eq!(
        filtered_probe(&*snap),
        before,
        "snapshot == pre-write state"
    );
    assert_ne!(filtered_probe(&*s), before, "live store moved on");
    assert_eq!(snap.count_nodes(NodeKind::Symbol).unwrap(), 3);
    assert_eq!(s.count_nodes(NodeKind::Symbol).unwrap(), 0);
    assert_eq!(snap.count_nodes(NodeKind::Org).unwrap(), 2);
    assert_eq!(s.count_nodes(NodeKind::Org).unwrap(), 3);
    assert_eq!(snap.count_nodes(NodeKind::Repo).unwrap(), 2);
    assert_eq!(s.count_nodes(NodeKind::Repo).unwrap(), 3);
    assert_eq!(snap.count_nodes(NodeKind::File).unwrap(), 2);
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 3);
    let mut q = Query::new("foo");
    q.language = Some("rust".into());
    assert_eq!(snap.search(&q).unwrap().len(), 3);
    q.org = Some("o1".into());
    q.repo = Some("r1".into());
    q.limit = Some(1);
    assert_eq!(snap.search(&q).unwrap().len(), 1);
    q.grain = Grain::Symbol;
    q.symbol_kind = Some("method".into());
    q.limit = None;
    let got: Vec<_> = snap
        .search(&q)
        .unwrap()
        .into_iter()
        .map(|x| (x.symbol, x.count))
        .collect();
    assert_eq!(got, [(Some("S::a".into()), 2), (Some("S::b".into()), 1)]);
    let mut sq = SymbolQuery::new("*");
    sq.kind = Some("method".into());
    assert_eq!(snap.search_symbols(&sq).unwrap().len(), 2);
    assert!(s.search_symbols(&sq).unwrap().is_empty());
    sq.kind = Some("type".into());
    assert_eq!(snap.search_symbols(&sq).unwrap().len(), 1);
}

fn symbol_language_filter(h: &Harness) {
    let s = open(h);
    seed(&*s);
    // A same-named symbol in another language.
    let src = "fn a() {}\n";
    let ex = Extraction {
        has_errors: false,
        symbols: vec![sym("a", SymbolKind::Function, span_of(src, "fn a() {}"))],
        tokens: tokenize(src),
    };
    s.ingest_file("o1", "r1", "x.py", "python", &ex).unwrap();
    let mut q = SymbolQuery::new("a");
    assert_eq!(s.search_symbols(&q).unwrap().len(), 2);
    q.language = Some("python".into());
    let hits = s.search_symbols(&q).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].file, "x.py");
    q.language = Some("RUST".into());
    let hits = s.search_symbols(&q).unwrap();
    assert_eq!(hits.len(), 1, "language filter is case-insensitive");
    assert_eq!(hits[0].qualified, "S::a");
    q.language = Some("zig".into());
    assert!(s.search_symbols(&q).unwrap().is_empty());
    // --file combined with language and kind.
    let mut q = SymbolQuery::new("*");
    q.file = Some("x.py".into());
    q.language = Some("python".into());
    q.kind = Some("function".into());
    assert_eq!(s.search_symbols(&q).unwrap().len(), 1);
    q.file = Some("lib.rs".into());
    assert!(s.search_symbols(&q).unwrap().is_empty());
}

fn describe_repo_filter(h: &Harness) {
    let s = open(h);
    s.index_bytes("o", "r1", "a.txt", b"foo", None).unwrap();
    s.index_bytes("o", "r2", "b.txt", b"foo bar", None).unwrap();
    s.index_bytes("p", "r1", "c.txt", b"foo", None).unwrap();
    let key = |v: Vec<crate::RepoInfo>| -> Vec<(String, String)> {
        v.into_iter().map(|r| (r.org, r.repo)).collect()
    };
    let pair = |o: &str, r: &str| (o.to_string(), r.to_string());
    assert_eq!(
        key(s.describe(Some("o"), Some("r2")).unwrap()),
        [pair("o", "r2")]
    );
    assert_eq!(
        key(s.describe(None, Some("r1")).unwrap()),
        [pair("o", "r1"), pair("p", "r1")],
        "repo filter without org spans orgs"
    );
    assert_eq!(
        key(s.describe(Some("o"), None).unwrap()),
        [pair("o", "r1"), pair("o", "r2")]
    );
    assert!(s.describe(Some("p"), Some("r2")).unwrap().is_empty());
    for (o, r) in [
        (Some("o"), Some("r2")),
        (None, Some("r1")),
        (Some("p"), Some("r2")),
    ] {
        assert_eq!(
            s.describe(o, r).unwrap(),
            s.describe_by_scan(o, r).unwrap(),
            "{o:?}/{r:?}"
        );
    }
}

/// An org that does not exist and an org that exists but has no repo with the
/// filter both describe as an empty list (not an error); a repo emptied by
/// prune still exists.
fn describe_unknown_vs_empty(h: &Harness) {
    let s = open(h);
    assert!(s.describe(Some("nope"), None).unwrap().is_empty());
    s.index_bytes("o", "r", "a.txt", b"foo", None).unwrap();
    assert!(s.describe(Some("nope"), None).unwrap().is_empty());
    assert!(s.describe(Some("o"), Some("nope")).unwrap().is_empty());
    s.index_bytes_with_origin("o", "empty", "d.txt", b"x", None, Some(ORIGIN_DIRECTORY))
        .unwrap();
    s.prune_files("o", "empty", &HashSet::new(), false).unwrap();
    let d = s.describe(Some("o"), Some("empty")).unwrap();
    assert_eq!(d, s.describe_by_scan(Some("o"), Some("empty")).unwrap());
    assert!(d.iter().all(|r| r.files == 0));
    assert_eq!(
        s.describe(Some("nope"), None).unwrap(),
        s.describe_by_scan(Some("nope"), None).unwrap()
    );
}

/// Issue #323 fixture: `a/r1` (rust symbols + a directory-run file),
/// `a/r2`, `b/r1` (same repo name in another org) and `b/r3`.
fn delete_seed(s: &dyn Store) {
    for (o, r) in [("a", "r1"), ("a", "r2"), ("b", "r1"), ("b", "r3")] {
        s.ingest_file(o, r, "lib.rs", "rust", &rust_extraction(RUST))
            .unwrap();
    }
    s.index_bytes_with_origin("a", "r1", "d.txt", b"foo x", None, Some(ORIGIN_DIRECTORY))
        .unwrap();
}

/// Nothing of `org` (or of `org/repo`) is visible through any read.
fn assert_gone(s: &dyn Store, org: &str, repo: Option<&str>) {
    assert!(s.describe(Some(org), repo).unwrap().is_empty(), "describe");
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap(),
        "catalog vs scan"
    );
    let visible = |o: &str, r: &str| o == org && repo.is_none_or(|x| x == r);
    for info in s.describe(None, None).unwrap() {
        assert!(!visible(&info.org, &info.repo), "{info:?}");
    }
    for grain in [Grain::Token, Grain::File, Grain::Repo, Grain::Org] {
        let mut q = Query::new("foo");
        q.grain = grain;
        if grain == Grain::Org && repo.is_some() {
            continue; // the org's other repos still answer at org grain
        }
        for h in s.search(&q).unwrap() {
            let gone = h.org == org && repo.is_none_or(|x| h.repo.as_deref() == Some(x));
            assert!(!gone, "search {grain:?}: {h:?}");
        }
        q.org = Some(org.into());
        q.repo = repo.map(Into::into);
        assert!(
            s.search(&q).unwrap().is_empty(),
            "filtered search {grain:?}"
        );
    }
    for h in s.search_symbols(&SymbolQuery::new("*")).unwrap() {
        assert!(!visible(&h.org, &h.repo), "symbols: {h:?}");
    }
    assert_eq!(
        s.file_tokens(org, repo.unwrap_or("r1"), "lib.rs").unwrap(),
        None
    );
    let org_node = s.roots().unwrap().into_iter().find(|n| n.name == org);
    match (repo, org_node) {
        (None, n) => assert!(n.is_none(), "org node left: {n:?}"),
        (Some(r), Some(n)) => assert!(
            s.children(n.id).unwrap().iter().all(|c| c.name != r),
            "repo node left"
        ),
        (Some(_), None) => {}
    }
}

/// Deleting one repo removes it (files of every origin, the repo node and
/// its catalog rows) and nothing else; a dry run first reports the same
/// counts and changes nothing.
fn delete_repo(h: &Harness) {
    let s = open(h);
    delete_seed(&*s);
    let before = s.describe(None, None).unwrap();
    let info = s.describe(Some("a"), Some("r1")).unwrap().remove(0);
    let dry = s.delete_scope("a", Some("r1"), true).unwrap();
    assert_eq!(dry.repos, ["r1"]);
    assert_eq!(dry.files, info.files as u64);
    let lang = |f: fn(&crate::LanguageInfo) -> usize| -> u64 {
        info.languages.values().map(|l| f(l) as u64).sum()
    };
    assert_eq!(dry.symbols, lang(|l| l.symbols));
    assert_eq!(dry.tokens, lang(|l| l.tokens));
    assert!(dry.symbols > 0 && dry.tokens > 0);
    assert!(!dry.org_removed);
    assert_eq!(
        s.describe(None, None).unwrap(),
        before,
        "dry run changed nothing"
    );
    let done = s.delete_scope("a", Some("r1"), false).unwrap();
    assert_eq!(done, dry, "dry run == real run");
    assert_gone(&*s, "a", Some("r1"));
    let after = s.describe(None, None).unwrap();
    let keep: Vec<_> = before
        .into_iter()
        .filter(|i| !(i.org == "a" && i.repo == "r1"))
        .collect();
    assert_eq!(after, keep, "other repos untouched");
    // `b/r1` (same repo name) still answers.
    assert!(s.file_tokens("b", "r1", "lib.rs").unwrap().is_some());
    let mut q = SymbolQuery::new("a");
    q.org = Some("b".into());
    assert_eq!(s.search_symbols(&q).unwrap().len(), 2);
    // Re-indexing the deleted repo starts from empty.
    s.index_bytes("a", "r1", "n.txt", b"foo", None).unwrap();
    let d = s.describe(Some("a"), Some("r1")).unwrap();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].files, 1);
    assert!(!d[0].open_batch, "no stale open batch after a delete");
    assert_eq!(d, s.describe_by_scan(Some("a"), Some("r1")).unwrap());
}

/// Deleting an org removes all its repos and the org node; deleting an
/// org's last repo removes the org node too.
fn delete_org(h: &Harness) {
    let s = open(h);
    delete_seed(&*s);
    let b_before = s.describe(Some("b"), None).unwrap();
    let dry = s.delete_scope("a", None, true).unwrap();
    assert_eq!(dry.repos, ["r1", "r2"]);
    assert_eq!(dry.files, 3);
    assert!(dry.org_removed);
    assert_eq!(s.roots().unwrap().len(), 2, "dry run changed nothing");
    assert_eq!(s.delete_scope("a", None, false).unwrap(), dry);
    assert_gone(&*s, "a", None);
    assert_eq!(s.describe(Some("b"), None).unwrap(), b_before);
    assert_eq!(s.count_nodes(NodeKind::Org).unwrap(), 1);
    assert_eq!(s.count_nodes(NodeKind::Repo).unwrap(), 2);
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 2);
    // The last repo of `b`, one at a time.
    assert!(!s.delete_scope("b", Some("r1"), false).unwrap().org_removed);
    let last = s.delete_scope("b", Some("r3"), false).unwrap();
    assert!(last.org_removed);
    assert_gone(&*s, "b", None);
    assert!(s.roots().unwrap().is_empty());
    assert!(s.describe(None, None).unwrap().is_empty());
    assert_eq!(s.count_nodes(NodeKind::Symbol).unwrap(), 0);
    assert_eq!(s.count_nodes(NodeKind::Token).unwrap(), 0);
}

/// Deleting an org or repo that does not exist is a no-op with empty
/// stats, not an error (so a retry or replay answers alike), dry run or
/// not; so is deleting the same thing twice. A repo emptied by prune is
/// still a repo and is deleted.
fn delete_missing(h: &Harness) {
    let s = open(h);
    let empty = crate::DeleteStats::default();
    for dry in [true, false] {
        for (o, r) in [("", None), ("", Some("r")), ("o", Some(""))] {
            assert!(
                matches!(s.delete_scope(o, r, dry), Err(StoreError::Rejected(_))),
                "empty {o:?}/{r:?}"
            );
        }
        assert_eq!(s.delete_scope("nope", None, dry).unwrap(), empty);
        assert_eq!(s.delete_scope("nope", Some("r"), dry).unwrap(), empty);
    }
    delete_seed(&*s);
    let before = s.describe(None, None).unwrap();
    for dry in [true, false] {
        assert_eq!(s.delete_scope("nope", None, dry).unwrap(), empty);
        assert_eq!(s.delete_scope("a", Some("nope"), dry).unwrap(), empty);
        assert_eq!(
            s.delete_scope("A", None, dry).unwrap(),
            empty,
            "case-sensitive"
        );
    }
    assert_eq!(s.describe(None, None).unwrap(), before);
    assert!(!s
        .delete_scope("a", Some("r2"), false)
        .unwrap()
        .repos
        .is_empty());
    assert_eq!(
        s.delete_scope("a", Some("r2"), false).unwrap(),
        empty,
        "twice"
    );
    // The issue's empty shell: a repo pruned to 0 files.
    s.index_bytes_with_origin("c", "shell", "d.txt", b"x", None, Some(ORIGIN_DIRECTORY))
        .unwrap();
    s.prune_files("c", "shell", &HashSet::new(), false).unwrap();
    assert_eq!(s.describe(Some("c"), None).unwrap().len(), 1);
    let d = s.delete_scope("c", Some("shell"), false).unwrap();
    assert_eq!((d.repos.len(), d.files, d.org_removed), (1, 0, true));
    assert_gone(&*s, "c", None);
    assert_eq!(s.delete_scope("c", None, false).unwrap(), empty);
}

fn default_origin(h: &Harness) {
    let s = open(h);
    let file_origin = |s: &dyn Store, p: &str| {
        let t = s.file_tokens("o", "r", p).unwrap().unwrap();
        s.parent(t[0].id).unwrap().unwrap().origin
    };
    s.ingest_file("o", "r", "a.txt", "text", &plain("foo\n"))
        .unwrap();
    assert_eq!(
        file_origin(&*s, "a.txt"),
        None,
        "ingest_file sets no origin"
    );
    s.index_bytes("o", "r", "b.txt", b"foo", None).unwrap();
    assert_eq!(
        file_origin(&*s, "b.txt"),
        None,
        "index_bytes sets no origin"
    );
    s.ingest_file_with_origin(
        "o",
        "r",
        "a.txt",
        "text",
        &plain("foo\n"),
        Some(ORIGIN_DIRECTORY),
    )
    .unwrap();
    assert_eq!(file_origin(&*s, "a.txt").as_deref(), Some(ORIGIN_DIRECTORY));
    // Re-ingesting with the default origin clears it again.
    s.ingest_file("o", "r", "a.txt", "text", &plain("foo\n"))
        .unwrap();
    assert_eq!(file_origin(&*s, "a.txt"), None);
    // So neither is ever pruned.
    let gone = s.prune_files("o", "r", &HashSet::new(), false).unwrap();
    assert!(gone.is_empty());
}

/// Rows come back in (org, repo, file, offset) order at every grain, and
/// `limit` is a prefix of the unlimited result.
fn order_and_limit_determinism(h: &Harness) {
    let s = open(h);
    // Insert out of order on purpose.
    let src = "fn o() { foo(); }\nfn p() { foo(); foo(); }\n";
    let ex = Extraction {
        has_errors: false,
        symbols: vec![
            sym("o", SymbolKind::Function, span_of(src, "fn o() { foo(); }")),
            sym(
                "p",
                SymbolKind::Function,
                span_of(src, "fn p() { foo(); foo(); }"),
            ),
        ],
        tokens: tokenize(src),
    };
    for (o, r, f) in [
        ("b", "r", "z.rs"),
        ("a", "s", "a.rs"),
        ("a", "r", "m.rs"),
        ("a", "r", "b.rs"),
    ] {
        s.ingest_file(o, r, f, "rust", &ex).unwrap();
    }
    let s2 = s.snapshot().unwrap();
    for grain in [
        Grain::Token,
        Grain::Symbol,
        Grain::Method,
        Grain::Class,
        Grain::File,
        Grain::Repo,
        Grain::Org,
    ] {
        let mut q = Query::new("foo");
        q.grain = grain;
        let all = s.search(&q).unwrap();
        assert!(!all.is_empty());
        let key = |h: &crate::Hit| {
            (
                h.org.clone(),
                h.repo.clone(),
                h.file.clone(),
                h.span.map(|x| x.start),
            )
        };
        let keys: Vec<_> = all.iter().map(key).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(
            keys, sorted,
            "{grain:?}: ordered by (org, repo, file, offset)"
        );
        assert_eq!(s.search(&q).unwrap(), all, "{grain:?}: repeatable");
        assert_eq!(s2.search(&q).unwrap(), all, "{grain:?}: snapshot agrees");
        for n in 0..=all.len() + 1 {
            q.limit = Some(n);
            let l = s.search(&q).unwrap();
            assert_eq!(l[..], all[..n.min(all.len())], "{grain:?} limit {n}");
        }
    }
    let mut q = SymbolQuery::new("*");
    let all = s.search_symbols(&q).unwrap();
    let keys: Vec<_> = all
        .iter()
        .map(|h| {
            (
                h.org.clone(),
                h.repo.clone(),
                h.file.clone(),
                h.span.map(|x| x.start),
            )
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    for n in 0..=all.len() {
        q.limit = Some(n);
        assert_eq!(s.search_symbols(&q).unwrap()[..], all[..n]);
    }
    // `search_symbols` sorts by (org, repo, file, offset, qualified name, node
    // id), so at a shared offset the shorter qualified name (the enclosing
    // symbol) comes first; the id only breaks ties beyond that.
    let src = "struct S { x: u8 }\n";
    let inner = Extraction {
        has_errors: false,
        symbols: vec![
            sym("T", SymbolKind::Type, span_of(src, "struct S")),
            sym("S", SymbolKind::Type, span_of(src, "struct S { x: u8 }")),
        ],
        tokens: tokenize(src),
    };
    s.ingest_file("t", "r", "n.rs", "rust", &inner).unwrap();
    let mut q = SymbolQuery::new("*");
    q.org = Some("t".into());
    let names: Vec<_> = s
        .search_symbols(&q)
        .unwrap()
        .into_iter()
        .map(|h| h.qualified)
        .collect();
    assert_eq!(
        names,
        ["S", "S::T"],
        "enclosing first, whatever the input order"
    );
}

fn prune_empty_keep(h: &Harness) {
    let s = open(h);
    for p in ["a.txt", "b.txt"] {
        s.index_bytes_with_origin("o", "r", p, b"foo", None, Some(ORIGIN_DIRECTORY))
            .unwrap();
    }
    s.index_bytes("o", "r", "manual.txt", b"foo", None).unwrap();
    let none = HashSet::new();
    let dry = s.prune_files("o", "r", &none, true).unwrap();
    assert_eq!(dry, ["a.txt", "b.txt"], "sorted, directory files only");
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 3);
    let done = s.prune_files("o", "r", &none, false).unwrap();
    assert_eq!(done, ["a.txt", "b.txt"]);
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 1);
    assert!(s.file_tokens("o", "r", "manual.txt").unwrap().is_some());
    assert!(s.prune_files("o", "r", &none, false).unwrap().is_empty());
    assert!(s.prune_files("o", "nope", &none, false).unwrap().is_empty());
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// `vacuum` succeeds on an empty store and after churn, never changes what a
/// read returns, and is idempotent (a second run frees nothing more).
fn vacuum_preserves_reads(h: &Harness) {
    let s = open(h);
    s.vacuum().unwrap();
    s.index_bytes("o", "r", "a.txt", b"alpha beta", None)
        .unwrap();
    s.index_bytes("o", "r", "b.txt", b"beta", None).unwrap();
    // Replace a.txt so `alpha` is dead.
    s.index_bytes("o", "r", "a.txt", b"gamma", None).unwrap();
    let before = (
        s.search(&Query::new("gamma")).unwrap(),
        s.search(&Query::new("alpha")).unwrap(),
        s.describe(None, None).unwrap(),
    );
    assert_eq!(before.0.len(), 1);
    assert!(before.1.is_empty());
    s.vacuum().unwrap();
    let again = s.vacuum().unwrap();
    assert_eq!(again.terms_removed, 0, "second vacuum has nothing to free");
    let after = (
        s.search(&Query::new("gamma")).unwrap(),
        s.search(&Query::new("alpha")).unwrap(),
        s.describe(None, None).unwrap(),
    );
    assert_eq!(before, after);
    assert_eq!(s.search(&Query::new("beta")).unwrap().len(), 1);
    // Still writable afterwards, and a dead term can return.
    s.index_bytes("o", "r", "c.txt", b"alpha", None).unwrap();
    assert_eq!(s.search(&Query::new("alpha")).unwrap().len(), 1);
}

/// NUL separates catalog and name key fields, so it is rejected in org, repo
/// and language (and symbol `lang_kind`), and a rejected write stores nothing.
fn nul_handling(h: &Harness) {
    let s = open(h);
    let rejected = |r: Result<crate::IngestStats, StoreError>| {
        assert!(matches!(r, Err(StoreError::Rejected(_))), "{r:?}")
    };
    rejected(s.index_bytes("o\0x", "r", "a.txt", b"foo", None));
    rejected(s.index_bytes("o", "r\0x", "a.txt", b"foo", None));
    rejected(s.index_bytes("o", "r", "a.txt", b"foo", Some("te\0xt")));
    rejected(s.ingest_file("o", "r", "a.txt", "te\0xt", &plain("foo")));
    let mut ex = plain("foo");
    ex.symbols.push(SymbolDecl {
        owner: None,
        lang_kind: Some("k\0".into()),
        ..sym("f", SymbolKind::Function, span_of("foo", "foo"))
    });
    rejected(s.ingest_file("o", "r", "a.txt", "text", &ex));
    let mut ex = plain("foo");
    ex.symbols
        .push(sym("f", SymbolKind::Function, span_of("foo", "foo")).with_owner("T\0"));
    rejected(s.ingest_file("o", "r", "a.txt", "text", &ex));
    rejected(s.ingest_file("", "r", "a.txt", "text", &plain("foo")));
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 0);
    assert_eq!(s.count_nodes(NodeKind::Org).unwrap(), 0);
    assert!(s.describe(None, None).unwrap().is_empty());
    // NUL in file content makes it binary unless it is UTF-16 (ADR 0007 C5,
    // one check on every path), and NUL in a query matches nothing rather
    // than erroring.
    assert!(matches!(
        s.index_bytes("o", "r", "n.txt", b"foo\0bar", None),
        Err(StoreError::Binary(_))
    ));
    s.index_bytes("o", "r", "n.txt", b"foo bar", None).unwrap();
    assert!(s.search(&Query::new("fo\0o")).unwrap().is_empty());
    let mut q = Query::new("foo");
    q.org = Some("o\0".into());
    assert!(s.search(&q).unwrap().is_empty());
    assert!(s
        .search_symbols(&SymbolQuery::new("a\0b"))
        .unwrap()
        .is_empty());
}

/// A [`PreparedFile::remote`](crate::PreparedFile::remote) file (ADR 0004
/// D2) carries raw bytes for a server to parse. An embedded store rejects it
/// in that file's slot (the other files of the call are stored as usual); a
/// client backend (`accepts_remote_prepared`) forwards it and stores it like
/// any other file. Either way the file's normalized path, `bytes_len`,
/// footprint and `remote_parts` are what the constructor was given.
fn remote_prepared_is_rejected(h: &Harness) {
    let s = open(h);
    let bytes = b"alpha beta".to_vec();
    let remote = crate::PreparedFile::remote(
        "o",
        "r",
        "./src/../src/remote.txt",
        bytes.clone(),
        Some("Text".into()),
        Some(ORIGIN_DIRECTORY.into()),
    );
    assert_eq!(remote.path(), "src/remote.txt", "normalized like prepare");
    assert_eq!(remote.language(), "text");
    assert_eq!(remote.bytes_len(), bytes.len());
    assert!(!remote.is_unchanged());
    assert!(remote.memory_footprint() >= bytes.len());
    let parts = remote.remote_parts().expect("remote parts");
    assert_eq!(parts.org, "o");
    assert_eq!(parts.repo, "r");
    assert_eq!(parts.path, "src/remote.txt");
    assert_eq!(parts.bytes, bytes.as_slice());
    assert_eq!(parts.language, Some("text"));
    assert_eq!(parts.origin, Some(ORIGIN_DIRECTORY));
    let no_lang = crate::PreparedFile::remote("o", "r", "x.txt", vec![], None, None);
    assert_eq!(no_lang.language(), "");
    assert_eq!(no_lang.remote_parts().unwrap().language, None);

    let local = s
        .prepare(
            "o",
            "r",
            &bf("local.txt", b"gamma"),
            IndexOptions::default(),
        )
        .unwrap();
    // A remote backend's own `prepare` is remote too.
    assert_eq!(local.remote_parts().is_some(), h.accepts_remote_prepared);
    let results = s
        .index_prepared("o", "r", vec![local, remote], IndexOptions::default())
        .unwrap();
    assert_eq!(results.len(), 2);
    let local_stats = results[0].as_ref().expect("local file stored");
    assert_eq!(local_stats.path, "local.txt");
    if h.accepts_remote_prepared {
        let stats = results[1]
            .as_ref()
            .expect("remote file stored by the server");
        assert_eq!(stats.path, "src/remote.txt");
        assert_eq!(stats.language, "text");
        assert_eq!(s.search(&Query::new("alpha")).unwrap().len(), 1);
        assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 2);
    } else {
        match &results[1] {
            Err(StoreError::Rejected(msg)) => assert_eq!(
                msg,
                "remote-prepared file cannot be committed to an embedded store"
            ),
            other => panic!("embedded store must reject a remote-prepared file, got {other:?}"),
        }
        assert!(s.search(&Query::new("alpha")).unwrap().is_empty());
        assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 1);
        // The rejection reaches nothing: no org/repo/file rows for it.
        assert!(s.file_tokens("o", "r", "src/remote.txt").unwrap().is_none());
    }
    assert_eq!(s.search(&Query::new("gamma")).unwrap().len(), 1);
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// Fixed-query differential harness (configuration equivalence): seed two
/// empty stores with the same fixed corpus, run a fixed query set at every
/// grain and filter, and require identical results (rows and order). `a` and
/// `b` are the same store type in two configurations (chunk size, cache
/// size, jobs, compaction, reopened or not), or a reference store and a
/// candidate implementation (`RemoteStore`). Panics naming the first
/// differing query. Both stores may already hold the same data (see
/// [`run_crash_rerun_differential`]); they must not hold different data.
pub fn run_differential(a: &dyn Store, b: &dyn Store) {
    for s in [a, b] {
        differential_seed(s);
        matrix_seed(s);
    }
    let grains = [
        Grain::Token,
        Grain::Symbol,
        Grain::Method,
        Grain::Class,
        Grain::File,
        Grain::Repo,
        Grain::Org,
    ];
    for text in [
        "foo",
        "bar",
        "S",
        "(",
        "missing",
        "fn",
        "a",
        "dup",
        "z",
        "x",
        "\u{1F600}",
        "let",
        ENC_ID,
        ENC_LATIN,
        ENC_CJK,
        "Shape",
        "Big",
        "Red",
    ] {
        for grain in grains {
            let mut q = Query::new(text);
            q.grain = grain;
            let mut variants = vec![("plain", q.clone())];
            q.language = Some("rust".into());
            variants.push(("rust", q.clone()));
            q.language = None;
            q.org = Some("o1".into());
            q.repo = Some("r1".into());
            q.limit = Some(2);
            variants.push(("o1/r1/limit2", q.clone()));
            q.limit = None;
            q.org = None;
            q.repo = None;
            for n in [0, 1, 3, 5] {
                q.limit = Some(n);
                variants.push(("limit", q.clone()));
            }
            q.limit = None;
            q.class = Some(graph_core::TokenClass::Identifier);
            variants.push(("class", q.clone()));
            q.class = None;
            q.symbol_kind = Some("method".into());
            variants.push(("method", q.clone()));
            q.symbol_kind = Some("function".into());
            variants.push(("function", q.clone()));
            q.symbol_kind = Some("struct".into());
            variants.push(("struct", q));
            for (tag, q) in variants {
                assert_eq!(
                    a.search(&q).unwrap(),
                    b.search(&q).unwrap(),
                    "search {text}/{grain:?}/{tag}"
                );
            }
        }
    }
    for pat in [
        "*", "a", "S", "m*", "nope", "dup", "dup*", "z", "q", "b", "T", "Shape", "Big", "Red",
        "Color", "Missing", "s", "SHAPE", "sh*", "RED", "DUP*",
        // ADR 0011: infix and suffix, folded and exact below.
        "*ha*", "*HA*", "*up*", "*ap*", "*ed", "*ape", "*zz*", "*\u{e9}*",
    ] {
        let mut q = SymbolQuery::new(pat);
        let mut variants = vec![q.clone()];
        for n in [0, 2, 4] {
            q.limit = Some(n);
            variants.push(q.clone());
        }
        q.limit = None;
        q.file = Some("eq.rs".into());
        variants.push(q.clone());
        q.file = None;
        q.kind = Some("method".into());
        variants.push(q.clone());
        q.kind = None;
        q.language = Some("rust".into());
        variants.push(q.clone());
        q.language = None;
        q.limit = Some(1);
        variants.push(q.clone());
        // ADR 0010 D4: the exact-case path too.
        q.limit = None;
        q.exact_case = true;
        variants.push(q);
        for q in variants {
            assert_eq!(
                a.search_symbols(&q).unwrap(),
                b.search_symbols(&q).unwrap(),
                "symbols {q:?}"
            );
        }
    }
    for (o, r) in [
        (None, None),
        (Some("o1"), None),
        (Some("o1"), Some("r1")),
        (None, Some("r2")),
        (Some("zz"), None),
        (Some("gone"), None),
        (Some("o1"), Some("doomed")),
    ] {
        assert_eq!(
            portable(a.describe(o, r).unwrap()),
            portable(b.describe(o, r).unwrap()),
            "describe {o:?}/{r:?}"
        );
    }
    for s in [a, b] {
        assert!(s.describe(Some("gone"), None).unwrap().is_empty());
        assert!(s.describe(Some("o1"), Some("doomed")).unwrap().is_empty());
        assert!(s.roots().unwrap().iter().all(|n| n.name != "gone"));
    }
    for k in [
        NodeKind::Org,
        NodeKind::Repo,
        NodeKind::File,
        NodeKind::Symbol,
    ] {
        assert_eq!(
            a.count_nodes(k).unwrap(),
            b.count_nodes(k).unwrap(),
            "count {k:?}"
        );
    }
    differential_traversal(a, b);
    // ADR 0010 D4: each side's folded index agrees with its own symbols.
    assert_fold_agrees(a, "differential a");
    assert_fold_agrees(b, "differential b");
    for (o, r, p) in [
        ("o1", "r1", "lib.rs"),
        ("o2", "r2", "main.zig"),
        ("o1", "r1", "none"),
        ("o1", "r3", "bom_crlf.rs"),
        ("o1", "r3", "cr.rs"),
        ("o1", "r3", "eq.rs"),
        ("o2", "r3", "astral.txt"),
        ("o2", "r3", "empty.txt"),
        ("o2", "enc", "u8.txt"),
        ("o2", "enc", "le.txt"),
        ("o2", "enc", "be.txt"),
        ("o2", "enc", "w1252.txt"),
        ("o2", "enc", "sjis.txt"),
        ("o2", "enc", "hinted.txt"),
    ] {
        // Node ids are opaque, so compare content and spans only.
        let tok = |s: &dyn Store| {
            s.file_tokens(o, r, p).unwrap().map(|v| {
                v.into_iter()
                    .map(|n| (n.name, n.span, n.token_class))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(tok(a), tok(b), "file_tokens {p}");
    }
}

/// Epic story 58 (#276), the first half of an old-writer history: files of
/// `zz/old` whose symbol names [`run_differential`] queries. A test writes
/// this with the current binary, then [`old_writer_phase2`] with a binary
/// that does not maintain the derived tables, reopens, and compares the
/// result with a fresh index of both phases by `run_differential`.
pub fn old_writer_phase1(s: &dyn Store) {
    for (path, names) in [
        ("a.cs", &["Shape", "Red"][..]),
        ("b.cs", &["Big"][..]),
        ("c.cs", &["Color", "dup"][..]),
    ] {
        let (_, ex) = line_symbols(names);
        s.ingest_file_with_origin("zz", "old", path, "casetoy", &ex, Some(ORIGIN_DIRECTORY))
            .unwrap();
    }
}

/// The second half of the story-58 history (see [`old_writer_phase1`]): a
/// rename that keeps every count (`a.cs`), a prune (`c.cs`) and a new file.
pub fn old_writer_phase2(s: &dyn Store) {
    let (_, ex) = line_symbols(&["Missing", "Big"]);
    s.ingest_file_with_origin("zz", "old", "a.cs", "casetoy", &ex, Some(ORIGIN_DIRECTORY))
        .unwrap();
    let keep: HashSet<String> = ["a.cs", "b.cs"].iter().map(|p| p.to_string()).collect();
    assert_eq!(s.prune_files("zz", "old", &keep, false).unwrap(), ["c.cs"]);
    let (_, ex) = line_symbols(&["RED"]);
    s.ingest_file_with_origin("zz", "old", "d.cs", "casetoy", &ex, Some(ORIGIN_DIRECTORY))
        .unwrap();
}

/// What a store holding both story-58 phases must answer (ADR 0010 D4: the
/// case-insensitive path through `sym_fold`).
pub fn assert_old_writer_phases(s: &dyn Store) {
    let rows = |p: &str| -> Vec<(String, String)> { symbol_rows(s, p, false) };
    let want = |v: &[(&str, &str)]| -> Vec<(String, String)> {
        v.iter()
            .map(|(f, n)| (f.to_string(), n.to_string()))
            .collect()
    };
    assert_eq!(rows("shape"), want(&[]), "renamed away");
    assert_eq!(rows("missing"), want(&[("a.cs", "Missing")]), "renamed to");
    assert_eq!(rows("color"), want(&[]), "pruned");
    assert_eq!(
        rows("red"),
        want(&[("d.cs", "RED")]),
        "renamed away, then added elsewhere"
    );
    assert_eq!(
        rows("BIG"),
        want(&[("a.cs", "Big"), ("b.cs", "Big")]),
        "both files"
    );
    assert_fold_agrees(s, "old writer");
}

/// A snapshot export of the store under test (issue #337): copy it to
/// `dest` with `cancel` checked and `progress` called at most once per the
/// given number of copied bytes (and at every table's end).
pub type ExportFn<'a> = dyn Fn(
        &std::path::Path,
        &crate::CancelToken,
        u64,
        &mut dyn FnMut(&crate::ExportProgress),
    ) -> Result<(), StoreError>
    + 'a;

/// Open a finished export as a store.
pub type OpenCopyFn<'a> = dyn Fn(&std::path::Path) -> Box<dyn Store> + 'a;

/// Snapshot export progress and cancellation (issue #337), for a store
/// that can export itself (`export`; not part of the [`Store`] trait, so
/// not in [`CASES`]): `s` must be empty on entry, `dir` an empty directory.
///
/// * A full export reports progress whose bytes, rows and tables only grow,
///   ends with every table done and every row copied, and names every
///   table at its end.
/// * An export cancelled before it starts, in the middle of the largest
///   table, or on the report of its last table's end (everything copied,
///   nothing committed yet) fails with [`StoreError::Cancelled`] and leaves no file at its destination; the
///   store keeps answering as before, a later export to the same path
///   succeeds and answers like the uncancelled one, and the store still
///   takes writes.
pub fn run_export_progress_and_cancel(
    s: &dyn Store,
    export: &ExportFn<'_>,
    open_copy: &OpenCopyFn<'_>,
    dir: &std::path::Path,
) {
    use crate::{CancelToken, ExportProgress};
    let bodies: Vec<(String, String)> = (0..6)
        .map(|i| {
            (
                format!("f{i}.txt"),
                format!("foo bar{i} baz {}\n", "qux ".repeat(i + 1)),
            )
        })
        .collect();
    let files: Vec<BatchFile<'_>> = bodies
        .iter()
        .map(|(p, b)| BatchFile {
            path: p,
            bytes: b.as_bytes(),
            language: Some("text"),
            origin: Some(ORIGIN_DIRECTORY),
            ..Default::default()
        })
        .collect();
    let r = s
        .index_batch("o", "r", &files, IndexOptions::default())
        .unwrap();
    assert!(r.iter().all(|r| r.is_ok()), "{r:?}");
    let reads = |st: &dyn Store| {
        (
            st.search(&Query::new("foo")).unwrap(),
            st.search(&Query::new("qux")).unwrap().len(),
            st.count_nodes(NodeKind::File).unwrap(),
            st.describe(None, None).unwrap(),
        )
    };
    let before = reads(s);

    // A full export, reporting after every row.
    let full = dir.join("full.redb");
    let mut seen: Vec<ExportProgress> = Vec::new();
    export(&full, &CancelToken::new(), 1, &mut |p| seen.push(p.clone())).unwrap();
    assert!(!seen.is_empty(), "progress was reported");
    for w in seen.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        assert!(
            b.bytes_written >= a.bytes_written,
            "bytes grow: {a:?} -> {b:?}"
        );
        assert!(
            b.rows_written >= a.rows_written,
            "rows grow: {a:?} -> {b:?}"
        );
        assert!(
            b.tables_done >= a.tables_done,
            "tables grow: {a:?} -> {b:?}"
        );
        assert_eq!(
            (a.rows_total, a.tables_total),
            (b.rows_total, b.tables_total),
            "totals are fixed"
        );
    }
    let last = seen.last().unwrap();
    assert_eq!(last.tables_done, last.tables_total, "{last:?}");
    assert_eq!(last.rows_written, last.rows_total, "{last:?}");
    assert!(last.bytes_written > 0 && last.rows_total > 0, "{last:?}");
    // Each table's end is one report (tables_done moved), naming it.
    let mut ended: Vec<String> = Vec::new();
    let mut done = 0;
    for p in &seen {
        if p.tables_done > done {
            assert_eq!(p.tables_done, done + 1, "one table at a time: {p:?}");
            done = p.tables_done;
            ended.push(p.table.clone());
        }
    }
    let distinct: HashSet<&String> = ended.iter().collect();
    assert_eq!(ended.len() as u32, last.tables_total, "{ended:?}");
    assert_eq!(distinct.len(), ended.len(), "every table once: {ended:?}");
    // The largest table by rows is copied in more than one report, so a
    // cancel can land inside it.
    let mid_table = {
        let mut rows: BTreeMap<String, u64> = BTreeMap::new();
        let mut prev = 0;
        for p in &seen {
            *rows.entry(p.table.clone()).or_default() += p.rows_written - prev;
            prev = p.rows_written;
        }
        rows.into_iter().max_by_key(|(_, n)| *n).unwrap()
    };
    assert!(mid_table.1 >= 3, "a table with several rows: {mid_table:?}");

    let cancelled_at =
        |name: &str, dest: &std::path::Path, when: &dyn Fn(&ExportProgress) -> bool| {
            let token = CancelToken::new();
            let mut last: Option<ExportProgress> = None;
            let r = export(dest, &token, 1, &mut |p| {
                last = Some(p.clone());
                if when(p) {
                    token.cancel();
                }
            });
            assert!(
                matches!(r, Err(StoreError::Cancelled(_))),
                "{name}: a cancelled export fails as cancelled: {r:?}"
            );
            assert!(!dest.exists(), "{name}: no partial snapshot is left behind");
            assert_eq!(reads(s), before, "{name}: the store still answers");
            last
        };
    let dest = dir.join("cancelled.redb");

    // Before it starts: nothing is copied, nothing reported.
    let token = CancelToken::new();
    token.cancel();
    let mut calls = 0;
    let r = export(&dest, &token, 1, &mut |_| calls += 1);
    assert!(matches!(r, Err(StoreError::Cancelled(_))), "{r:?}");
    assert!(!dest.exists(), "pre-cancelled: no file");
    assert_eq!(calls, 0, "pre-cancelled: nothing copied");
    assert_eq!(reads(s), before);

    // In the middle of the largest table.
    let table = mid_table.0.clone();
    let start = std::cell::Cell::new(None::<u64>);
    let last = cancelled_at("mid-table", &dest, &|p| {
        if p.table != table {
            return false;
        }
        if start.get().is_none() {
            start.set(Some(p.rows_written));
        }
        // Its second row: at least one more row of it is never copied.
        start.get().is_some_and(|first| p.rows_written > first)
    })
    .expect("reported before the cancel");
    assert_eq!(last.table, table, "stopped in {table}: {last:?}");
    assert!(last.tables_done < last.tables_total, "{last:?}");
    assert!(last.rows_written < last.rows_total, "{last:?}");

    // On the last table's end report: everything is copied, nothing committed.
    let last = cancelled_at("last table end", &dest, &|p| {
        p.tables_done == p.tables_total
    })
    .expect("reported");
    assert_eq!(last.tables_done, last.tables_total);

    // A later export to the same path succeeds and equals the full one.
    export(
        &dest,
        &CancelToken::new(),
        crate::EXPORT_REPORT_BYTES,
        &mut |_| {},
    )
    .unwrap();
    {
        let a = open_copy(&full);
        let b = open_copy(&dest);
        assert_eq!(reads(&*a), before, "the full copy answers like the store");
        assert_eq!(reads(&*b), before, "the re-export answers like the store");
    }

    // The store still takes writes.
    let r = s
        .index_batch(
            "o",
            "r",
            &[BatchFile {
                path: "late.txt",
                bytes: b"lateword",
                language: Some("text"),
                origin: Some(ORIGIN_DIRECTORY),
                ..Default::default()
            }],
            IndexOptions::default(),
        )
        .unwrap();
    assert!(r.iter().all(|r| r.is_ok()), "{r:?}");
    assert_eq!(s.search(&Query::new("lateword")).unwrap().len(), 1);
}

/// A snapshot export is one point in time (issue #336), for a store that
/// can export itself (as for [`run_export_progress_and_cancel`]; `s` must
/// be empty on entry, `dir` an empty directory): a write that commits while
/// an export is running (here from the export's first progress report, on
/// the exporting thread, after the export has taken its view) is in the
/// store afterwards and not in the copy, which answers exactly like the
/// store did when the export began. A second export then has it.
pub fn run_export_is_point_in_time(
    s: &dyn Store,
    export: &ExportFn<'_>,
    open_copy: &OpenCopyFn<'_>,
    dir: &std::path::Path,
) {
    use crate::CancelToken;
    let file = |path: &'static str, bytes: &'static [u8]| BatchFile {
        path,
        bytes,
        language: Some("text"),
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    };
    let r = s
        .index_batch(
            "o",
            "r",
            &[file("a.txt", b"alpha beta"), file("b.txt", b"beta gamma")],
            // ADR 0015: the recorded run travels with the copy.
            recording(Some("rev-1"), "h"),
        )
        .unwrap();
    assert!(r.iter().all(|r| r.is_ok()), "{r:?}");
    let reads = |st: &dyn Store| {
        (
            st.search(&Query::new("beta")).unwrap(),
            st.search(&Query::new("midexport")).unwrap().len(),
            st.count_nodes(NodeKind::File).unwrap(),
            st.describe(None, None).unwrap(),
        )
    };
    let before = reads(s);
    assert_eq!(before.3[0].indexed_revision.as_deref(), Some("rev-1"));
    let copy = dir.join("point-in-time.redb");
    let mut wrote = false;
    export(&copy, &CancelToken::new(), 1, &mut |_| {
        if !wrote {
            wrote = true;
            let r = s
                .index_batch(
                    "o",
                    "r",
                    &[file("mid.txt", b"midexport beta")],
                    IndexOptions::default(),
                )
                .unwrap();
            assert!(r.iter().all(|r| r.is_ok()), "{r:?}");
        }
    })
    .unwrap();
    assert!(wrote, "the export reported progress");
    let after = reads(s);
    assert_eq!(after.1, 1, "the store has the write");
    assert_eq!(after.2, before.2 + 1);
    let opened = open_copy(&copy);
    assert_eq!(
        reads(&*opened),
        before,
        "the copy is the store as of the export's start"
    );
    let later = dir.join("later.redb");
    export(
        &later,
        &CancelToken::new(),
        crate::EXPORT_REPORT_BYTES,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(reads(&*open_copy(&later)), after, "a later export has it");
}

/// Crash-then-rerun equivalence: `crashed` indexes a batch that fails with a
/// storage error part-way (a file whose language holds a NUL poisons its
/// chunk: earlier chunks may stay committed, later files are never reached),
/// then re-runs the batch without the poison; `fresh` indexes the good batch
/// once. Both must then answer every query identically -- including after a
/// prune and after the fixed [`run_differential`] corpus is added on top --
/// so a crashed-and-resumed index is indistinguishable from a clean one
/// whatever the chunking. Both stores must be empty on entry.
pub fn run_crash_rerun_differential(fresh: &dyn Store, crashed: &dyn Store) {
    let names = [
        "a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt", "g.txt", "h.txt",
    ];
    // ADR 0007: a UTF-16 file (auto) and a Shift_JIS one (hinted) too.
    let le = utf16("foo \u{e9}t\u{e9} bar\n", false, true);
    let sjis = legacy("foo \u{65e5}\u{672c}\n", encoding_rs::SHIFT_JIS);
    let bodies: [&[u8]; 8] = [
        b"foo bar baz",
        b"foo (bar) qux",
        b"let x = foo;",
        b"bar bar bar",
        "\u{1F600} foo".as_bytes(),
        b"fn dup() { dup(); }",
        &le,
        &sjis,
    ];
    let good: Vec<BatchFile<'_>> = names
        .iter()
        .zip(bodies)
        .map(|(n, b)| BatchFile {
            path: n,
            bytes: b,
            language: Some("text"),
            origin: Some(ORIGIN_DIRECTORY),
            encoding: (*n == "h.txt").then_some(encoding_rs::SHIFT_JIS),
            ..Default::default()
        })
        .collect();
    // Poison after the third file: with small chunks the first files commit
    // and the rest never run; with one big chunk nothing commits.
    let mut poisoned = good[..3].to_vec();
    poisoned.push(BatchFile {
        path: "nul.txt",
        bytes: b"foo",
        language: Some("a\0b"),
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    });
    poisoned.extend_from_slice(&good[3..]);
    assert!(
        crashed
            .index_batch("o", "r", &poisoned, recording(Some("bad"), "h"))
            .is_err(),
        "the poisoned batch must fail"
    );
    let rerun = crashed
        .index_batch("o", "r", &good, recording(Some("good"), "h"))
        .unwrap();
    assert!(rerun.iter().all(|r| r.is_ok()), "{rerun:?}");
    let once = fresh
        .index_batch("o", "r", &good, recording(Some("good"), "h"))
        .unwrap();
    assert!(once.iter().all(|r| r.is_ok()), "{once:?}");
    let same = |what: &str| {
        assert_eq!(
            portable(fresh.describe(None, None).unwrap()),
            portable(crashed.describe(None, None).unwrap()),
            "describe {what}"
        );
        assert_eq!(
            crashed.describe(None, None).unwrap(),
            crashed.describe_by_scan(None, None).unwrap(),
            "catalog vs scan {what}"
        );
        for k in [
            NodeKind::Org,
            NodeKind::Repo,
            NodeKind::File,
            NodeKind::Symbol,
        ] {
            assert_eq!(
                fresh.count_nodes(k).unwrap(),
                crashed.count_nodes(k).unwrap(),
                "count {k:?} {what}"
            );
        }
        for n in names {
            let tok = |s: &dyn Store| {
                s.file_tokens("o", "r", n).unwrap().map(|v| {
                    v.into_iter()
                        .map(|t| (t.name, t.span, t.token_class))
                        .collect::<Vec<_>>()
                })
            };
            assert_eq!(tok(fresh), tok(crashed), "file_tokens {n} {what}");
        }
        for text in [
            "foo",
            "bar",
            "dup",
            "x",
            "(",
            "\u{1F600}",
            "missing",
            "\u{e9}t\u{e9}",
            "\u{65e5}\u{672c}",
        ] {
            for grain in [
                Grain::Token,
                Grain::Symbol,
                Grain::Method,
                Grain::Class,
                Grain::File,
                Grain::Repo,
                Grain::Org,
            ] {
                let mut q = Query::new(text);
                q.grain = grain;
                assert_eq!(
                    fresh.search(&q).unwrap(),
                    crashed.search(&q).unwrap(),
                    "search {text}/{grain:?} {what}"
                );
            }
        }
        assert_eq!(
            fresh.search_symbols(&SymbolQuery::new("*")).unwrap(),
            crashed.search_symbols(&SymbolQuery::new("*")).unwrap(),
            "symbols {what}"
        );
        assert_fold_agrees(crashed, what);
        assert!(
            !fresh.search(&Query::new("foo")).unwrap().is_empty(),
            "the corpus is indexed {what}"
        );
    };
    same("after rerun");
    // ADR 0015: the rerun, not the crashed batch, is the recorded run.
    assert_eq!(
        crashed.describe(Some("o"), Some("r")).unwrap()[0]
            .indexed_revision
            .as_deref(),
        Some("good")
    );
    // The rerun skipped whatever the crash had committed, and stored the rest.
    assert_eq!(crashed.count_nodes(NodeKind::File).unwrap(), names.len());
    let keep: HashSet<String> = ["a.txt", "d.txt"].iter().map(|s| s.to_string()).collect();
    assert_eq!(
        fresh.prune_files("o", "r", &keep, false).unwrap(),
        crashed.prune_files("o", "r", &keep, false).unwrap()
    );
    same("after prune");
    // Issue #323: deleting a repo (and with it its org) after the rerun
    // leaves the crashed store equal to the fresh one too.
    for s in [fresh, crashed] {
        s.index_batch("side", "s", &good[..2], IndexOptions::default())
            .unwrap();
    }
    assert_eq!(
        fresh.delete_scope("side", Some("s"), false).unwrap(),
        crashed.delete_scope("side", Some("s"), false).unwrap()
    );
    same("after delete");
    run_differential(fresh, crashed);
}

fn differential_seed(s: &dyn Store) {
    seed(s);
    s.ingest_file("o1", "r1", "own.toy", "toy", &owner_extraction())
        .unwrap();
    // Issue #149: owner hints resolved in sibling files of one directory.
    for (p, src) in PKG_FILES {
        s.ingest_file("o1", "r1", p, "pkgtoy", &pkg_extraction(src))
            .unwrap();
    }
    s.index_bytes("o1", "r1", "notes.md", b"# foo\nbar (foo)\n", None)
        .unwrap();
    s.index_bytes("o1", "r2", "m.txt", b"foo mfoo m\n", None)
        .unwrap();
    // A Windows-style path (#100, #120): stored as `sub/dir/.gitignore`.
    s.index_bytes("o1", "r2", r"sub\dir\.gitignore", b"foo x\n", None)
        .unwrap();
    // ADR 0007: encoded files (auto-detected and hinted) answer alike on
    // every backend and configuration.
    for fx in enc_fixtures() {
        let opts = IndexOptions {
            encoding: fx.hint,
            ..Default::default()
        };
        let path = fx.path.replace(".toy", ".txt");
        s.index_bytes_opts("o2", "enc", &path, &fx.bytes, None, None, opts)
            .unwrap();
    }
    // And a lossy one (a `utf-8` hint on windows-1252 bytes), so the
    // catalog's lossy count and the hits' `lossy` are compared too.
    let lossy = IndexOptions {
        encoding: Some(encoding_rs::UTF_8),
        ..Default::default()
    };
    // ADR 0010 D3: attributed symbols, one straddling a checkpoint block, so
    // name positions are compared on every backend and configuration.
    for (p, src, syms) in name_pos_fixtures() {
        s.ingest_file("o3", "attr", p, "attrtoy", &decl_extraction(&src, &syms))
            .unwrap();
    }
    let st = s
        .index_bytes_opts(
            "o2",
            "enc",
            "lossy.txt",
            &legacy("CustomerId caf\u{e9}\n", encoding_rs::WINDOWS_1252),
            None,
            None,
            lossy,
        )
        .unwrap();
    assert!(st.lossy);
    // Issue #323: an org and a repo that were indexed and then deleted
    // leave nothing behind on any backend or configuration.
    for (o, r) in [("gone", "g1"), ("gone", "g2"), ("o1", "doomed")] {
        s.index_bytes(o, r, "x.rs", b"fn foo() { bar(); }\n", Some("rust"))
            .unwrap();
    }
    s.ingest_file("o1", "doomed", "y.rs", "rust", &rust_extraction(RUST))
        .unwrap();
    let d = s.delete_scope("gone", None, false).unwrap();
    assert_eq!(d.repos, ["g1", "g2"]);
    assert!(d.org_removed);
    let d = s.delete_scope("o1", Some("doomed"), false).unwrap();
    assert_eq!(d.repos, ["doomed"]);
    assert!(!d.org_removed);
}

/// A batch re-index of unchanged bytes still refreshes the file's origin, in
/// both directions, and prune follows the origin.
fn batch_origin_refresh(h: &Harness) {
    let s = open(h);
    let origin_of = |s: &dyn Store| {
        let t = s.file_tokens("o", "r", "a.txt").unwrap().unwrap();
        s.parent(t[0].id).unwrap().unwrap().origin
    };
    let run = |origin| {
        let f = BatchFile {
            path: "a.txt",
            bytes: b"foo bar",
            language: Some("text"),
            origin,
            ..Default::default()
        };
        s.index_batch("o", "r", &[f], IndexOptions::default())
            .unwrap()
            .remove(0)
            .unwrap()
    };
    assert!(!run(None).unchanged);
    assert_eq!(origin_of(&*s), None);
    assert!(
        run(Some(ORIGIN_DIRECTORY)).unchanged,
        "content skip still applies"
    );
    assert_eq!(origin_of(&*s).as_deref(), Some(ORIGIN_DIRECTORY));
    let none = HashSet::new();
    assert_eq!(s.prune_files("o", "r", &none, true).unwrap(), ["a.txt"]);
    assert!(run(None).unchanged);
    assert_eq!(origin_of(&*s), None, "origin cleared again");
    assert!(s.prune_files("o", "r", &none, true).unwrap().is_empty());
}

/// Stable projection of a node (ids are opaque per store).
type Proj = (
    String,
    String,
    Option<Span>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn proj(n: &Node) -> Proj {
    (
        format!("{:?}", n.kind),
        n.name.clone(),
        n.span,
        n.token_class.map(|c| format!("{c:?}")),
        n.symbol_kind.map(|k| format!("{k:?}")),
        n.lang_kind.clone(),
    )
}

fn projs(v: &[Node]) -> Vec<Proj> {
    v.iter().map(proj).collect()
}

fn names(v: &[Node]) -> Vec<&str> {
    v.iter().map(|n| n.name.as_str()).collect()
}

/// The org id of a file, found from its first token.
fn org_of_file(s: &dyn Store, org: &str, repo: &str, path: &str) -> NodeId {
    let t = s.file_tokens(org, repo, path).unwrap().unwrap();
    s.ancestors(t[0].id).unwrap().last().unwrap().id
}

/// Containment invariants for every node under `root`: a node's children are
/// exactly the nodes of `descendants(root)` whose parent it is, in the same
/// order, and each child names it as its parent.
fn check_tree(s: &dyn Store, root: NodeId) {
    let all = s.descendants(root).unwrap();
    let mut ids = vec![root];
    ids.extend(all.iter().map(|n| n.id));
    for id in ids {
        let kids = s.children(id).unwrap();
        let want: Vec<&Node> = all.iter().filter(|n| n.parent == Some(id)).collect();
        assert_eq!(
            kids.iter().map(|k| k.id).collect::<Vec<_>>(),
            want.iter().map(|k| k.id).collect::<Vec<_>>(),
            "children of {id}"
        );
        // Descendants are depth first: a node comes before its children.
        let pos = |x: NodeId| all.iter().position(|n| n.id == x);
        for k in &kids {
            assert_eq!(k.parent, Some(id));
            if let Some(p) = pos(id) {
                assert!(p < pos(k.id).unwrap(), "parent before child");
            }
        }
        if let Some(n) = all.iter().find(|n| n.id == id) {
            let anc = s.ancestors(id).unwrap();
            assert_eq!(
                anc.first().map(|a| a.id),
                n.parent,
                "ancestors start at the parent"
            );
            assert_eq!(anc.last().map(|a| a.kind), Some(NodeKind::Org));
        }
    }
}

/// children / descendants / ancestors: containment, order, leaf and unknown ids.
fn traversal(h: &Harness) {
    let s = open(h);
    seed(&*s);
    // Symbols with tokens before, between and after them.
    let src = "x y\nfn a() { foo(); }\nz\n";
    let mut ex = plain(src);
    ex.symbols.push(sym(
        "a",
        SymbolKind::Function,
        span_of(src, "fn a() { foo(); }"),
    ));
    s.ingest_file("o1", "r1", "mixed.rs", "rust", &ex).unwrap();
    let org = org_of_file(&*s, "o1", "r1", "lib.rs");

    // Org -> repo -> file -> top-level symbol; one top-level symbol in lib.rs.
    let repos = s.children(org).unwrap();
    assert_eq!(names(&repos), ["r1"]);
    let files = s.children(repos[0].id).unwrap();
    assert_eq!(names(&files), ["lib.rs", "mixed.rs"]);
    let top = s.children(files[0].id).unwrap();
    assert_eq!(names(&top), ["S"]);
    assert_eq!(top[0].kind, NodeKind::Symbol);

    // S holds its own tokens and the two methods, in source order.
    let in_s = s.children(top[0].id).unwrap();
    assert_eq!(names(&in_s), ["impl", "S", "{", "a", "b", "}"]);
    assert_eq!(in_s[3].kind, NodeKind::Symbol);
    let in_a = s.children(in_s[3].id).unwrap();
    assert_eq!(names(&in_a).join(" "), "fn a ( ) { foo ( ) ; foo ( ) ; }");
    assert!(in_a.iter().all(|n| n.kind == NodeKind::Token));

    // Tokens outside any symbol are children of the file, in source order.
    let mixed = s.children(files[1].id).unwrap();
    assert_eq!(names(&mixed), ["x", "y", "a", "z"]);
    assert_eq!(
        mixed.iter().map(|n| n.kind).collect::<Vec<_>>(),
        [
            NodeKind::Token,
            NodeKind::Token,
            NodeKind::Symbol,
            NodeKind::Token
        ]
    );
    let d = s.descendants(files[1].id).unwrap();
    assert_eq!(
        names(&d).join(" "),
        "x y a fn a ( ) { foo ( ) ; } z",
        "depth first, a symbol before its tokens"
    );

    // A file without symbols lists all its tokens.
    let zig_org = org_of_file(&*s, "o2", "r2", "main.zig");
    let zig_file = s.descendants(zig_org).unwrap();
    let zig_file_id = zig_file
        .iter()
        .find(|n| n.kind == NodeKind::File)
        .unwrap()
        .id;
    assert_eq!(
        s.children(zig_file_id).unwrap().len(),
        s.file_tokens("o2", "r2", "main.zig")
            .unwrap()
            .unwrap()
            .len()
    );

    // descendants of the org: repo, files, symbols and tokens, each once.
    let all = s.descendants(org).unwrap();
    let toks = ["lib.rs", "mixed.rs"]
        .iter()
        .map(|p| s.file_tokens("o1", "r1", p).unwrap().unwrap().len())
        .sum::<usize>();
    assert_eq!(all.len(), 1 + 2 + 4 + toks);
    let ids: HashSet<NodeId> = all.iter().map(|n| n.id).collect();
    assert_eq!(ids.len(), all.len(), "no node twice");
    check_tree(&*s, org);
    check_tree(&*s, zig_org);

    // Ancestors, nearest first: a token in `a`, then S, the file, repo, org.
    let t = s.file_tokens("o1", "r1", "lib.rs").unwrap().unwrap();
    let leaf = t.iter().find(|n| n.name == "foo").unwrap();
    let anc = s.ancestors(leaf.id).unwrap();
    assert_eq!(names(&anc), ["a", "S", "lib.rs", "r1", "o1"]);
    assert_eq!(
        anc.iter().map(|n| n.kind).collect::<Vec<_>>(),
        [
            NodeKind::Symbol,
            NodeKind::Symbol,
            NodeKind::File,
            NodeKind::Repo,
            NodeKind::Org
        ]
    );
    assert!(s.ancestors(org).unwrap().is_empty());

    // Leaves and unknown ids have no children or descendants.
    assert!(s.children(leaf.id).unwrap().is_empty());
    assert!(s.descendants(leaf.id).unwrap().is_empty());
    for bogus in [0, u64::MAX, u64::MAX / 3] {
        assert!(s.children(bogus).unwrap().is_empty(), "children {bogus}");
        assert!(s.descendants(bogus).unwrap().is_empty());
        assert!(s.ancestors(bogus).unwrap().is_empty());
    }

    // The same answers through a snapshot.
    let snap = s.snapshot().unwrap();
    assert_eq!(projs(&snap.descendants(org).unwrap()), projs(&all));
}

/// More shapes for the differential: BOM, CRLF, bare CR, astral text, equal-span
/// and zero-length symbols, tokens outside symbols, an empty file.
fn matrix_seed(s: &dyn Store) {
    let src =
        "\u{feff}fn a() {\r\n    foo();\r\n}\r\nfn b() {\r    foo();\r}\rlet \u{1F600} = 1;\n";
    let mut ex = plain(src);
    ex.symbols.push(sym(
        "a",
        SymbolKind::Function,
        span_of(src, "fn a() {\r\n    foo();\r\n}"),
    ));
    ex.symbols.push(sym(
        "b",
        SymbolKind::Function,
        span_of(src, "fn b() {\r    foo();\r}"),
    ));
    s.ingest_file("o1", "r3", "bom_crlf.rs", "rust", &ex)
        .unwrap();
    let src = "fn a() {\rfoo();\r}\r";
    let mut ex = plain(src);
    ex.symbols.push(sym(
        "a",
        SymbolKind::Function,
        span_of(src, "fn a() {\rfoo();\r}"),
    ));
    s.ingest_file("o1", "r3", "cr.rs", "rust", &ex).unwrap();
    // Three symbols with one span (two share a name), a zero-length symbol,
    // and a token outside every symbol.
    let src = "fn q() { bar(); }\nfoo();\n";
    let whole = span_of(src, "fn q() { bar(); }");
    let mut zero = span_of(src, "foo();");
    zero.end = zero.start;
    zero.end_line = zero.start_line;
    zero.end_col = zero.start_col;
    let mut ex = plain(src);
    ex.symbols.push(sym("dup", SymbolKind::Function, whole));
    ex.symbols.push(sym("dup", SymbolKind::Method, whole));
    ex.symbols.push(sym("dup2", SymbolKind::Type, whole));
    ex.symbols.push(sym("z", SymbolKind::Other, zero));
    s.ingest_file("o1", "r3", "eq.rs", "rust", &ex).unwrap();
    s.index_bytes(
        "o2",
        "r3",
        "astral.txt",
        "foo \u{1F600} foo\r\nx\r".as_bytes(),
        None,
    )
    .unwrap();
    s.index_bytes("o2", "r3", "empty.txt", b"", None).unwrap();
}

/// Compare children, descendants and ancestors of two stores through stable
/// projections, from every org that holds a probe file.
fn differential_traversal(a: &dyn Store, b: &dyn Store) {
    for (o, r, p) in [
        ("o1", "r1", "lib.rs"),
        ("o2", "r2", "main.zig"),
        ("o1", "r3", "eq.rs"),
    ] {
        let (ra, rb) = (org_of_file(a, o, r, p), org_of_file(b, o, r, p));
        let (da, db) = (a.descendants(ra).unwrap(), b.descendants(rb).unwrap());
        assert_eq!(projs(&da), projs(&db), "descendants of {o}");
        for (na, nb) in da.iter().zip(&db) {
            assert_eq!(
                projs(&a.children(na.id).unwrap()),
                projs(&b.children(nb.id).unwrap()),
                "children of {}",
                na.name
            );
            assert_eq!(
                projs(&a.ancestors(na.id).unwrap()),
                projs(&b.ancestors(nb.id).unwrap()),
                "ancestors of {}",
                na.name
            );
        }
        check_tree(a, ra);
        check_tree(b, rb);
    }
}

/// A third-party extractor for a language the built-in table does not know,
/// claiming its own extensions (any case, leading dot optional).
struct ToyExtractor;

impl Extractor for ToyExtractor {
    fn language(&self) -> &str {
        "ToyLang"
    }
    fn version(&self) -> String {
        "toy-1".into()
    }
    fn extensions(&self) -> &[&str] {
        &["TOY", ".toyx", "py"]
    }
    fn extract(&self, source: &str) -> Extraction {
        let body = source.trim_end();
        Extraction {
            has_errors: false,
            symbols: vec![SymbolDecl {
                owner: None,
                name: "whole".into(),
                kind: SymbolKind::Other,
                lang_kind: Some("toy_file".into()),
                span: span_of(source, body),
            }],
            tokens: tokenize(source),
        }
    }
}

/// An extractor registered at open time is used for the extensions it
/// claims (auto-detected language), and an explicit language still wins.
fn claimed_extension_extractor(h: &Harness) {
    let s = (h.open)(vec![Box::new(ToyExtractor)]).expect("open store");
    for (path, src) in [
        ("a.toy", "alpha beta\n"),
        ("dir/b.ToyX", "gamma\n"),
        // A claim overrides the built-in table (`py` is python there).
        ("e.py", "eps\n"),
    ] {
        s.index_bytes("o", "r", path, src.as_bytes(), None).unwrap();
    }
    // An explicit language overrides the claim: fallback, no symbols.
    s.index_bytes("o", "r", "c.toy", b"delta\n", Some("zig"))
        .unwrap();
    let hits = s.search_symbols(&SymbolQuery::new("whole")).unwrap();
    let mut files: Vec<(&str, Option<&str>, Option<&str>)> = hits
        .iter()
        .map(|h| {
            (
                h.file.as_str(),
                h.language.as_deref(),
                h.lang_kind.as_deref(),
            )
        })
        .collect();
    files.sort();
    assert_eq!(
        files,
        vec![
            ("a.toy", Some("toylang"), Some("toy_file")),
            ("dir/b.ToyX", Some("toylang"), Some("toy_file")),
            ("e.py", Some("toylang"), Some("toy_file")),
        ]
    );
    let info = s.describe(Some("o"), Some("r")).unwrap();
    let langs: Vec<&String> = info[0].languages.keys().collect();
    assert_eq!(langs, vec!["toylang", "zig"]);
}

/// #74: a store opened without an extractor that indexed stored files names
/// that language and the stored extractor version. A client backend reports
/// its server's gaps (#165: the server parses, so its registry decides), so
/// every backend answers the same.
fn extractor_gaps_name_a_missing_extractor(h: &Harness) {
    let s = (h.open)(vec![Box::new(ToyExtractor)]).expect("open store");
    s.index_bytes("o", "r", "a.toy", b"alpha beta\n", None)
        .unwrap();
    s.index_bytes("o", "r2", "b.toy", b"gamma\n", None).unwrap();
    // Pre-extracted symbols (no fingerprint) never count as a gap.
    s.ingest_file("o", "r", "lib.rs", "rust", &rust_extraction(RUST))
        .unwrap();
    assert_eq!(s.extractor_gaps(None, None).unwrap(), vec![]);
    drop(s);
    let s = open(h);
    let gaps = s.extractor_gaps(None, None).unwrap();
    let scoped = s.extractor_gaps(Some("o"), Some("r2")).unwrap();
    let unknown = s.extractor_gaps(Some("nope"), None).unwrap();
    let before = s.search(&Query::new("alpha")).unwrap();
    let g = |repo: &str| crate::ExtractorGap {
        org: "o".into(),
        repo: repo.into(),
        language: "toylang".into(),
        stored_version: "toy-1".into(),
        symbols: 1,
    };
    assert_eq!(gaps, vec![g("r"), g("r2")]);
    assert_eq!(scoped, vec![g("r2")]);
    let msg = gaps[0].to_string();
    assert!(msg.contains("toylang") && msg.contains("toy-1"), "{msg}");
    assert!(unknown.is_empty());
    // Asking changes nothing.
    assert_eq!(s.search(&Query::new("alpha")).unwrap(), before);
    // Once re-indexed without the extractor, no symbols remain: no gap.
    s.index_bytes_opts(
        "o",
        "r2",
        "b.toy",
        b"gamma\n",
        Some("toylang"),
        None,
        IndexOptions {
            reindex: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(s.extractor_gaps(Some("o"), Some("r2")).unwrap().is_empty());
}

/// Extractor gaps under a scope (ADR 0013 D5): gaps in a visible repo and
/// in a hidden repo that shares its name with a visible one in another
/// org. Unfiltered and repo-only `extractor_gaps_with` list only the
/// visible gaps; the hidden org named is refused; a missing one is today's
/// answer.
fn scoped_extractor_gaps(h: &Harness) {
    let s = (h.open)(vec![Box::new(ToyExtractor)]).expect("open store");
    for (o, r) in [("vis", "r"), ("hid", "r"), ("vis", "r2")] {
        s.index_bytes(o, r, "a.toy", b"alpha beta\n", None).unwrap();
    }
    drop(s);
    let s = open(h);
    let g = |org: &str, repo: &str| crate::ExtractorGap {
        org: org.into(),
        repo: repo.into(),
        language: "toylang".into(),
        stored_version: "toy-1".into(),
        symbols: 1,
    };
    assert_eq!(
        s.extractor_gaps(None, None).unwrap(),
        vec![g("hid", "r"), g("vis", "r"), g("vis", "r2")],
        "unscoped: every gap"
    );
    let opts = crate::ReadOpts::scoped(crate::ReadScope::from_rules(crate::ScopeRules {
        orgs: ["vis".to_string()].into(),
        ..Default::default()
    }));
    assert_eq!(
        s.extractor_gaps_with(None, None, &opts).unwrap(),
        vec![g("vis", "r"), g("vis", "r2")]
    );
    assert_eq!(
        s.extractor_gaps_with(None, Some("r"), &opts).unwrap(),
        vec![g("vis", "r")],
        "repo-only filter: the visible match only"
    );
    match s.extractor_gaps_with(Some("hid"), None, &opts) {
        Err(StoreError::PermissionDenied { action, .. }) => assert_eq!(action, "read"),
        other => panic!("expected PermissionDenied, got {other:?}"),
    }
    assert!(s
        .extractor_gaps_with(Some("nope"), None, &opts)
        .unwrap()
        .is_empty());
    let all = crate::ReadOpts::default();
    assert_eq!(
        s.extractor_gaps_with(None, None, &all).unwrap(),
        s.extractor_gaps(None, None).unwrap()
    );
}

/// #90: `space_usage`, where a backend reports it, is consistent (live
/// data within the file) and changes no read.
fn space_usage_is_consistent(h: &Harness) {
    let s = open(h);
    s.index_bytes("o", "r", "a.txt", b"alpha beta", None)
        .unwrap();
    let before = s.search(&Query::new("alpha")).unwrap();
    if let Some(u) = s.space_usage().unwrap() {
        assert!(u.live_bytes > 0 && u.live_bytes <= u.file_bytes, "{u:?}");
    }
    assert_eq!(s.search(&Query::new("alpha")).unwrap(), before);
}

/// Stats with the backend-specific node id blanked, for comparing two repos.
fn stats_proj(r: &Result<crate::IngestStats, StoreError>) -> String {
    match r {
        Ok(st) => {
            let mut st = st.clone();
            st.file_id = 0;
            format!("{st:?}")
        }
        Err(e) => format!("Err({e})"),
    }
}

fn prepare_all(
    s: &dyn Store,
    repo: &str,
    files: &[BatchFile<'_>],
    opts: IndexOptions,
) -> Vec<crate::PreparedFile> {
    files
        .iter()
        .map(|f| s.prepare("o", repo, f, opts.clone()).unwrap())
        .collect()
}

/// `index_prepared_counted` stores and answers exactly as `index_prepared`
/// does, and reports at least one commit per call (#89); the count itself
/// depends on the chunk size, so only its lower bound is portable.
fn prepared_counted_matches_uncounted(h: &Harness) {
    let s = (h.open)(vec![]).expect("open store");
    let f = |p, b: &'static [u8]| BatchFile {
        path: p,
        bytes: b,
        language: None,
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    };
    let files = [f("a.txt", b"foo bar\n"), f("b.txt", b"baz foo\n")];
    let d = IndexOptions::default();
    let prep = |repo| {
        files
            .iter()
            .map(|file| s.prepare("o", repo, file, d.clone()).unwrap())
            .collect::<Vec<_>>()
    };
    let plain = s.index_prepared("o", "a", prep("a"), d.clone()).unwrap();
    let (counted, commits) = s
        .index_prepared_counted("o", "b", prep("b"), d.clone())
        .unwrap();
    assert!(commits >= 1, "a call commits at least once");
    let (x, y): (Vec<_>, Vec<_>) = (
        plain.iter().map(stats_proj).collect(),
        counted.iter().map(stats_proj).collect(),
    );
    assert_eq!(x, y, "per-file outcomes");
    let toks = |repo| s.file_tokens("o", repo, "b.txt").unwrap().map(|v| v.len());
    assert_eq!(toks("a"), toks("b"));
    // An empty call still answers (and commits nothing visible).
    let (none, _) = s
        .index_prepared_counted("o", "c", vec![], d.clone())
        .unwrap();
    assert!(none.is_empty());
}

/// `prepare` + `index_prepared` stores exactly what `index_batch` stores for
/// the same inputs: same per-file outcomes (in order), same tokens and
/// symbols, same catalog. Files are prepared on several threads at once.
fn prepared_matches_batch(h: &Harness) {
    let s = (h.open)(vec![Box::new(BadSpans)]).expect("open store");
    let lib = RUST.as_bytes();
    let f = |p, b: &'static [u8], l: Option<&'static str>| BatchFile {
        path: p,
        bytes: b,
        language: l,
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    };
    let files = [
        f("src/lib.rs", lib, Some("rust")),
        f("./notes.md", b"# foo\nbar (foo)\n", None),
        f("bad.c", b"bad", Some("conf-bad")),
        f("bin.dat", b"\xff\xfe", None),
        f("m.txt", b"foo mfoo m\n", None),
        f("src/lib.rs", b"fn dup() {}\n", Some("rust")),
    ];
    for opts in [
        IndexOptions::default(),
        IndexOptions {
            reindex: true,
            ..Default::default()
        },
    ] {
        let batch = s.index_batch("o", "a", &files, opts.clone()).unwrap();
        let prepared: Vec<_> = std::thread::scope(|sc| {
            let hs: Vec<_> = files
                .iter()
                .map(|file| {
                    let s = &*s;
                    let opts = opts.clone();
                    sc.spawn(move || s.prepare("o", "b", file, opts).unwrap())
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(prepared[1].path(), "notes.md", "path is normalized");
        let committed = s.index_prepared("o", "b", prepared, opts.clone()).unwrap();
        let (x, y): (Vec<_>, Vec<_>) = (
            batch.iter().map(stats_proj).collect(),
            committed.iter().map(stats_proj).collect(),
        );
        assert_eq!(x, y, "per-file outcomes ({opts:?})");
    }
    for p in ["src/lib.rs", "notes.md", "m.txt", "bad.c", "bin.dat"] {
        let toks = |repo| {
            s.file_tokens("o", repo, p)
                .unwrap()
                .map(|v| v.iter().map(proj).collect::<Vec<_>>())
        };
        assert_eq!(toks("a"), toks("b"), "file_tokens {p}");
    }
    for q in ["foo", "dup", "m"] {
        let hits = |repo: &str| {
            let mut q = Query::new(q);
            q.repo = Some(repo.into());
            s.search(&q)
                .unwrap()
                .iter()
                .map(|h| h.count)
                .collect::<Vec<_>>()
        };
        assert_eq!(hits("a"), hits("b"), "search {q}");
    }
    let syms = |repo: &str| {
        let mut q = SymbolQuery::new("dup");
        q.repo = Some(repo.into());
        s.search_symbols(&q).unwrap().len()
    };
    assert_eq!(syms("a"), syms("b"));
    let d = s.describe(None, None).unwrap();
    assert_eq!(d, s.describe_by_scan(None, None).unwrap());
    let mut a = d.iter().find(|r| r.repo == "a").unwrap().clone();
    let b = d.iter().find(|r| r.repo == "b").unwrap();
    a.repo = "b".into();
    assert_eq!(format!("{a:?}"), format!("{b:?}"), "describe");
}

/// Counts `extract` calls for language `conf-count`.
struct Counting(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl Extractor for Counting {
    fn language(&self) -> &str {
        "conf-count"
    }
    fn extract(&self, src: &str) -> Extraction {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        plain(src)
    }
}

/// `prepare` skips extraction for a file stored with the same fingerprint
/// (and says so), unless `reindex`; the commit still refreshes `origin`.
/// A remote backend (`accepts_remote_prepared`) defers the check and the
/// extraction to the server, so its prepared file never says `unchanged`
/// and the extractor runs at commit; the stored outcome and the number of
/// extractions are the same either way, so those are asserted after each
/// commit.
fn prepare_skips_unchanged(h: &Harness) {
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s = (h.open)(vec![Box::new(Counting(n.clone()))]).expect("open store");
    let calls = || n.load(std::sync::atomic::Ordering::SeqCst);
    let local = !h.accepts_remote_prepared;
    let file = |origin| BatchFile {
        path: "a.cnt",
        bytes: b"foo bar",
        language: Some("conf-count"),
        origin,
        ..Default::default()
    };
    let first = prepare_all(&*s, "r", &[file(None)], IndexOptions::default());
    assert!(!first[0].is_unchanged());
    assert_eq!(first[0].bytes_len(), 7);
    if local {
        assert_eq!(calls(), 1, "extracted at prepare");
    }
    // Nothing is stored until the commit.
    assert!(s.file_tokens("o", "r", "a.cnt").unwrap().is_none());
    let out = s
        .index_prepared("o", "r", first, IndexOptions::default())
        .unwrap();
    assert!(!out[0].as_ref().unwrap().unchanged);
    assert_eq!(calls(), 1, "extracted exactly once");

    let again = prepare_all(
        &*s,
        "r",
        &[file(Some(ORIGIN_DIRECTORY))],
        IndexOptions::default(),
    );
    if local {
        assert!(again[0].is_unchanged());
    }
    assert_eq!(calls(), 1, "unchanged file not extracted");
    let out = s
        .index_prepared("o", "r", again, IndexOptions::default())
        .unwrap();
    assert!(out[0].as_ref().unwrap().unchanged);
    assert_eq!(calls(), 1, "unchanged file not extracted at commit either");
    let origin = s.file_tokens("o", "r", "a.cnt").unwrap().unwrap()[0].parent;
    let f = s.get(origin.unwrap()).unwrap().unwrap();
    assert_eq!(
        f.origin.as_deref(),
        Some(ORIGIN_DIRECTORY),
        "origin refreshed"
    );

    let forced = prepare_all(
        &*s,
        "r",
        &[file(None)],
        IndexOptions {
            reindex: true,
            ..Default::default()
        },
    );
    assert!(!forced[0].is_unchanged());
    if local {
        assert_eq!(calls(), 2, "reindex extracts");
    }
    let out = s
        .index_prepared(
            "o",
            "r",
            forced,
            IndexOptions {
                reindex: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(out[0].as_ref().unwrap().replaced);
    assert_eq!(calls(), 2, "reindex extracts exactly once more");
}

/// `prepare_with` against one `fingerprint_snapshot` per batch (#172)
/// stores exactly what `prepare` would: unchanged files are skipped (a
/// local backend says so at prepare time), changed and new ones stored, and
/// a snapshot gone stale before the commit, or one of another repo, still
/// ends in the right outcome.
fn prepare_with_snapshot(h: &Harness) {
    let s = open(h);
    let d = IndexOptions::default();
    let local = !h.accepts_remote_prepared;
    s.index_batch(
        "o",
        "r",
        &[bf("a.txt", b"alpha"), bf("b.txt", b"beta")],
        d.clone(),
    )
    .unwrap();
    let snap = s.fingerprint_snapshot("o", "r").unwrap();
    if local {
        assert_eq!(snap.len(), 2);
    }
    let files = [
        bf("a.txt", b"alpha"),
        bf("b.txt", b"beta CHANGED"),
        bf("c.txt", b"gamma"),
    ];
    let p: Vec<_> = files
        .iter()
        .map(|f| s.prepare_with("o", "r", f, d.clone(), &snap).unwrap())
        .collect();
    if local {
        assert!(p[0].is_unchanged() && !p[1].is_unchanged() && !p[2].is_unchanged());
    }
    // Stale: `a.txt` changes after the snapshot, before the commit.
    s.index_bytes("o", "r", "a.txt", b"alpha NEW", Some("text"))
        .unwrap();
    let out = s.index_prepared("o", "r", p, d.clone()).unwrap();
    let st: Vec<_> = out.iter().map(|r| r.as_ref().unwrap()).collect();
    assert!(st[0].replaced && !st[0].unchanged, "{:?}", st[0]);
    assert!(st[1].replaced, "{:?}", st[1]);
    assert!(!st[2].replaced && !st[2].unchanged, "{:?}", st[2]);
    for (q, n) in [("alpha", 1), ("NEW", 0), ("CHANGED", 1), ("gamma", 1)] {
        assert_eq!(s.search(&Query::new(q)).unwrap().len(), n, "{q}");
    }
    // Paths in subdirectories key the snapshot by their stored
    // (normalized, `/`-separated) path, whatever separator the caller sent.
    s.index_batch("o", "r", &[bf("a/b/c.txt", b"deep")], d.clone())
        .unwrap();
    let snap = s.fingerprint_snapshot("o", "r").unwrap();
    for path in ["a/b/c.txt", "a\\b\\c.txt"] {
        let p = s
            .prepare_with("o", "r", &bf(path, b"deep"), d.clone(), &snap)
            .unwrap();
        if local {
            assert!(p.is_unchanged(), "{path}");
        }
        let out = s.index_prepared("o", "r", vec![p], d.clone()).unwrap();
        assert!(out[0].as_ref().unwrap().unchanged, "{path}");
    }
    let p = s
        .prepare_with("o", "r", &bf("a/b/c.txt", b"deeper"), d.clone(), &snap)
        .unwrap();
    assert!(!p.is_unchanged());
    // Another repo's snapshot: the same outcome as a plain `prepare`.
    let other = s.fingerprint_snapshot("o", "elsewhere").unwrap();
    let p = s
        .prepare_with("o", "r", &bf("c.txt", b"gamma"), d.clone(), &other)
        .unwrap();
    if local {
        assert!(p.is_unchanged());
    }
    let out = s.index_prepared("o", "r", vec![p], d.clone()).unwrap();
    assert!(out[0].as_ref().unwrap().unchanged);
}

/// Per-file rejections (invalid spans, not UTF-8) come back in their slots,
/// in input order, and store nothing; their neighbours are stored.
fn prepared_rejections_in_order(h: &Harness) {
    let s = (h.open)(vec![Box::new(BadSpans)]).expect("open store");
    let f = |p, b: &'static [u8], l| BatchFile {
        path: p,
        bytes: b,
        language: l,
        origin: None,
        ..Default::default()
    };
    let files = [
        f("ok1.c", b"xxxx", Some("text")),
        f("bad.c", b"bad", Some("conf-bad")),
        f("bin.c", b"\x00\xff\x00", None),
        f("ok2.c", b"yyyy", Some("text")),
    ];
    let p = prepare_all(&*s, "r", &files, IndexOptions::default());
    let out = s
        .index_prepared("o", "r", p, IndexOptions::default())
        .unwrap();
    assert_eq!(out.len(), 4);
    assert!(out[0].is_ok() && out[3].is_ok());
    assert!(matches!(&out[1], Err(StoreError::InvalidSpan(m)) if m.contains("bad.c")));
    assert!(matches!(&out[2], Err(StoreError::Binary(m)) if m.contains("bin.c")));
    assert_eq!(s.count_nodes(NodeKind::File).unwrap(), 2);
    assert!(s
        .index_prepared("o", "r", vec![], IndexOptions::default())
        .unwrap()
        .is_empty());
}

/// The commit-time check is the authority, both ways: a file prepared as
/// unchanged that changed since is extracted and stored; a file prepared as
/// changed that someone stored meanwhile is reported unchanged.
fn prepared_changed_since_prepare(h: &Harness) {
    let s = open(h);
    let d = IndexOptions::default();
    s.index_batch("o", "r", &[bf("a.txt", b"foo bar")], d.clone())
        .unwrap();
    let p = prepare_all(&*s, "r", &[bf("a.txt", b"foo bar")], d.clone());
    // A remote backend defers the check to the server (never `unchanged`
    // at prepare time); the commit-time outcome below is the same.
    if !h.accepts_remote_prepared {
        assert!(p[0].is_unchanged());
    }
    s.index_bytes("o", "r", "a.txt", b"foo CHANGED", Some("text"))
        .unwrap();
    let out = s.index_prepared("o", "r", p, d.clone()).unwrap();
    let st = out[0].as_ref().unwrap();
    assert!(st.replaced && !st.unchanged && st.tokens == 2, "{st:?}");
    assert_eq!(s.search(&Query::new("bar")).unwrap().len(), 1);
    assert_eq!(s.search(&Query::new("CHANGED")).unwrap().len(), 0);

    let p = prepare_all(&*s, "r", &[bf("a.txt", b"foo new")], d.clone());
    assert!(!p[0].is_unchanged());
    s.index_batch("o", "r", &[bf("a.txt", b"foo new")], d.clone())
        .unwrap();
    let out = s.index_prepared("o", "r", p, d.clone()).unwrap();
    assert!(out[0].as_ref().unwrap().unchanged, "stored meanwhile");
}

/// Editing a stored file and preparing it without `reindex` extracts it and
/// the commit replaces the stored copy (the everyday incremental case).
fn prepared_changed_file_replaces(h: &Harness) {
    let s = open(h);
    let d = IndexOptions::default();
    s.index_batch("o", "r", &[bf("a.txt", b"foo")], d.clone())
        .unwrap();
    let p = prepare_all(&*s, "r", &[bf("a.txt", b"foo bar")], d.clone());
    assert!(!p[0].is_unchanged());
    assert_eq!(p[0].language(), "text");
    let out = s.index_prepared("o", "r", p, d.clone()).unwrap();
    let st = out[0].as_ref().unwrap();
    assert!(st.replaced && !st.unchanged, "{st:?}");
    assert_eq!(s.search(&Query::new("bar")).unwrap().len(), 1);
}

/// Stored paths are `/`-separated whatever the caller sent (#100, #120): a
/// `\` path from a Windows walk or client is the same file as its `/` twin
/// on every write path (batch, prepared, bytes, pre-extracted ingest), and
/// the language is read from the last component on either separator, so
/// `dir\.gitignore` is `unknown`, not `gitignore`.
fn backslash_paths(h: &Harness) {
    let s = open(h);
    let d = IndexOptions::default();
    let auto = |path| BatchFile {
        path,
        bytes: b"foo",
        language: None,
        origin: Some(ORIGIN_DIRECTORY),
        ..Default::default()
    };
    s.index_batch(
        "o",
        "r",
        &[auto(r"dir\.gitignore"), bf(r"src\a.txt", b"foo")],
        d.clone(),
    )
    .unwrap();
    let p = prepare_all(&*s, "r", &[bf(r"src\b.txt", b"foo")], d.clone());
    s.index_prepared("o", "r", p, d.clone()).unwrap();
    s.index_bytes("o", "r", r".\src\c.txt", b"foo", Some("text"))
        .unwrap();
    s.ingest_file("o", "r", r"src\lib.rs", "rust", &rust_extraction(RUST))
        .unwrap();
    for f in [
        "dir/.gitignore",
        "src/a.txt",
        "src/b.txt",
        "src/c.txt",
        "src/lib.rs",
    ] {
        assert!(s.file_tokens("o", "r", f).unwrap().is_some(), "{f}");
        let back = f.replace('/', "\\");
        assert!(s.file_tokens("o", "r", &back).unwrap().is_some(), "{back}");
    }
    let info = &s.describe(Some("o"), Some("r")).unwrap()[0];
    assert_eq!(info.files, 5, "{info:?}");
    let langs: Vec<_> = info.languages.keys().cloned().collect();
    assert_eq!(langs, ["rust", "text", "unknown"], "{info:?}");
    // The `/` twin of an indexed `\` path is the same, unchanged file.
    let st = s
        .index_batch("o", "r", &[bf("src/a.txt", b"foo")], d.clone())
        .unwrap();
    assert!(st[0].as_ref().unwrap().unchanged, "{st:?}");
    let mut files: Vec<_> = s
        .search(&Query::new("foo"))
        .unwrap()
        .into_iter()
        .filter_map(|h| h.file)
        .collect();
    files.sort();
    files.dedup();
    assert!(files.iter().all(|f| !f.contains('\\')), "{files:?}");
    let mut q = SymbolQuery::new("*");
    q.file = Some(r"src\lib.rs".into());
    assert_eq!(s.search_symbols(&q).unwrap().len(), 3);
}

/// A keep set spelled with `\` (a Windows caller) keeps the same files as
/// its `/` twin; it must not match nothing and prune everything.
fn prune_backslash_keep(h: &Harness) {
    let s = open(h);
    let d = IndexOptions::default();
    let files = [bf("src/a.txt", b"foo"), bf("src/b.txt", b"foo")];
    s.index_batch("o", "r", &files, d).unwrap();
    let keep: HashSet<String> = [r"src\a.txt".to_string()].into();
    assert_eq!(s.prune_files("o", "r", &keep, true).unwrap(), ["src/b.txt"]);
    assert_eq!(
        s.prune_files("o", "r", &keep, false).unwrap(),
        ["src/b.txt"]
    );
    assert!(s.file_tokens("o", "r", "src/a.txt").unwrap().is_some());
    assert!(s.file_tokens("o", "r", "src/b.txt").unwrap().is_none());
}

/// The same path twice in one batch (`./x` normalizes to `x`): the prepared
/// path stores what `index_batch` stores, the last copy winning.
fn prepared_duplicate_paths(h: &Harness) {
    let s = open(h);
    let d = IndexOptions::default();
    for repo in ["a", "b"] {
        s.index_batch("o", repo, &[bf("x.txt", b"foo B")], d.clone())
            .unwrap();
    }
    let files = [bf("x.txt", b"foo A"), bf("./x.txt", b"foo B")];
    let batch = s.index_batch("o", "a", &files, d.clone()).unwrap();
    let p = prepare_all(&*s, "b", &files, d.clone());
    let prepared = s.index_prepared("o", "b", p, d.clone()).unwrap();
    let (x, y): (Vec<_>, Vec<_>) = (
        batch.iter().map(stats_proj).collect(),
        prepared.iter().map(stats_proj).collect(),
    );
    assert_eq!(x.len(), 2);
    assert_eq!(
        x.iter().map(|v| v.replace("\"a\"", "")).collect::<Vec<_>>(),
        y.iter().map(|v| v.replace("\"b\"", "")).collect::<Vec<_>>()
    );
    for repo in ["a", "b"] {
        let toks = s.file_tokens("o", repo, "x.txt").unwrap().unwrap();
        assert_eq!(toks[1].name, "B", "{repo}: last copy wins");
    }
    // Committing to another repo than the one prepared for is refused.
    let p = prepare_all(&*s, "b", &[bf("y.txt", b"y")], d.clone());
    assert!(matches!(
        s.index_prepared("o", "a", p, d.clone()),
        Err(StoreError::Rejected(_))
    ));
    assert!(s.file_tokens("o", "a", "y.txt").unwrap().is_none());
}

/// A source where methods name their type by an owner hint instead of
/// nesting in it (issue #137; the shape of a Go receiver method), in a
/// language the store knows nothing about.
const OWNED: &str = "type T struct { foo int }
                     func (t T) m() { foo() }
                     func free() { foo() }
                     func (x Missing) n() { foo() }
                     func (t free) o() { foo() }
                     type U struct { k() { foo() } }
";

fn owner_extraction() -> Extraction {
    let d = |name: &str, kind, lang_kind: &str, needle: &str, owner: Option<&str>| SymbolDecl {
        name: name.into(),
        kind,
        lang_kind: Some(lang_kind.into()),
        span: span_of(OWNED, needle),
        owner: owner.map(Into::into),
    };
    Extraction {
        has_errors: false,
        symbols: vec![
            d(
                "T",
                SymbolKind::Type,
                "struct",
                "type T struct { foo int }",
                None,
            ),
            d(
                "m",
                SymbolKind::Method,
                "method",
                "func (t T) m() { foo() }",
                Some("T"),
            ),
            d(
                "free",
                SymbolKind::Function,
                "func",
                "func free() { foo() }",
                None,
            ),
            // An owner with no symbol of that name in the file.
            d(
                "n",
                SymbolKind::Method,
                "method",
                "func (x Missing) n() { foo() }",
                Some("Missing"),
            ),
            // An owner naming a symbol that is not type-like.
            d(
                "o",
                SymbolKind::Method,
                "method",
                "func (t free) o() { foo() }",
                Some("free"),
            ),
            d(
                "U",
                SymbolKind::Type,
                "struct",
                "type U struct { k() { foo() } }",
                None,
            ),
            // Nested by span in `U`: the enclosing type wins over the hint.
            d(
                "k",
                SymbolKind::Method,
                "method",
                "k() { foo() }",
                Some("T"),
            ),
        ],
        tokens: tokenize(OWNED),
    }
}

/// Issue #137: under the class grain, a hit that no type-like symbol
/// encloses by span (whatever the kind filter) rolls up under the type its owner hint names in the
/// same file (full span, qualified name, kind filter applied to the type);
/// an unresolvable hint is `no_matching_symbol`; span nesting wins over a
/// hint; the other grains ignore hints; `search_symbols` reports them; and a
/// hint survives a replace and a reopen.
fn owner_hint_class_grain(h: &Harness) {
    let s = open(h);
    s.ingest_file("o", "r", "own.toy", "toy", &owner_extraction())
        .unwrap();
    type Row = (Option<String>, usize, Option<Span>, bool);
    let rows = |s: &dyn Store, q: &Query| -> Vec<Row> {
        s.search(q)
            .unwrap()
            .into_iter()
            .map(|h| (h.symbol, h.count, h.span, h.no_matching_symbol))
            .collect()
    };
    let t = Some(span_of(OWNED, "type T struct { foo int }"));
    let u = Some(span_of(OWNED, "type U struct { k() { foo() } }"));
    let mut q = Query::new("foo");
    q.grain = Grain::Class;
    let want: Vec<Row> = vec![
        // `free`, `n` (unknown owner) and `o` (owner is a function).
        (None, 3, None, true),
        // The field and the body of `m`, rolled up under `T`.
        (Some("T".into()), 2, t, false),
        (Some("U".into()), 1, u, false),
    ];
    assert_eq!(rows(&*s, &q), want);
    let hit = &s.search(&q).unwrap()[1];
    assert_eq!(hit.symbol_kind, Some(SymbolKind::Type));
    assert_eq!(hit.lang_kind.as_deref(), Some("struct"));

    // The kind filter applies to the owner type.
    q.symbol_kind = Some("struct".into());
    assert_eq!(rows(&*s, &q), want);
    q.symbol_kind = Some("interface".into());
    assert_eq!(rows(&*s, &q), [(None, 6, None, true)]);
    q.symbol_kind = None;

    // The method grain ignores hints: `m` is its own row, unqualified.
    q.grain = Grain::Method;
    let got: Vec<_> = s
        .search(&q)
        .unwrap()
        .into_iter()
        .map(|h| h.symbol)
        .collect();
    assert!(got.contains(&Some("m".into())), "{got:?}");
    assert!(got.contains(&Some("U::k".into())), "{got:?}");

    // `search_symbols` reports the hint.
    let owner_of = |s: &dyn Store, n: &str| {
        s.search_symbols(&SymbolQuery::new(n)).unwrap()[0]
            .owner
            .clone()
    };
    assert_eq!(owner_of(&*s, "m").as_deref(), Some("T"));
    assert_eq!(owner_of(&*s, "k").as_deref(), Some("T"));
    assert_eq!(owner_of(&*s, "T"), None);

    // A hint survives a reopen, and a replace without hints drops it.
    drop(s);
    let s = open(h);
    q.grain = Grain::Class;
    assert_eq!(rows(&*s, &q), want);
    let mut plain_ex = owner_extraction();
    for d in &mut plain_ex.symbols {
        d.owner = None;
    }
    s.ingest_file("o", "r", "own.toy", "toy", &plain_ex)
        .unwrap();
    assert_eq!(owner_of(&*s, "m"), None);
    assert_eq!(
        rows(&*s, &q),
        [
            (None, 4, None, true),
            (Some("T".into()), 1, t, false),
            (Some("U".into()), 1, u, false),
        ]
    );
    // Nested symbols that both carry owners: the innermost one that
    // resolves wins; an unresolvable inner owner falls through to the outer.
    // A hit inside a type that the kind filter rejects does not fall back to
    // an owner hint: the hint is only for hits with no enclosing type.
    const NEST: &str = "type A struct {}\ntype B struct {}\nf() { g() { foo } h() { foo } }\ntype C interface { i() { foo } }\n";
    let n = |name: &str, kind, lk: Option<&str>, needle: &str, owner: Option<&str>| {
        let d = SymbolDecl::new(name, kind, lk.map(Into::into), span_of(NEST, needle));
        match owner {
            Some(o) => d.with_owner(o),
            None => d,
        }
    };
    let (ty, fun) = (SymbolKind::Type, SymbolKind::Function);
    let nest = Extraction {
        has_errors: false,
        symbols: vec![
            n("A", ty, Some("struct"), "type A struct {}", None),
            n("B", ty, Some("struct"), "type B struct {}", None),
            n("f", fun, None, "f() { g() { foo } h() { foo } }", Some("A")),
            n("g", fun, None, "g() { foo }", Some("B")),
            n("h", fun, None, "h() { foo }", Some("Nope")),
            n(
                "C",
                ty,
                Some("interface"),
                "type C interface { i() { foo } }",
                None,
            ),
            n("i", fun, None, "i() { foo }", Some("A")),
        ],
        tokens: tokenize(NEST),
    };
    s.ingest_file("o", "r2", "nest.toy", "toy", &nest).unwrap();
    let mut nq = q.clone();
    nq.grain = Grain::Class;
    nq.repo = Some("r2".into());
    let (a, b, c) = (
        Some(span_of(NEST, "type A struct {}")),
        Some(span_of(NEST, "type B struct {}")),
        Some(span_of(NEST, "type C interface { i() { foo } }")),
    );
    assert_eq!(
        rows(&*s, &nq),
        [
            (Some("A".into()), 1, a, false),
            (Some("B".into()), 1, b, false),
            (Some("C".into()), 1, c, false),
        ]
    );
    nq.symbol_kind = Some("struct".into());
    assert_eq!(
        rows(&*s, &nq),
        [
            (None, 1, None, true),
            (Some("A".into()), 1, a, false),
            (Some("B".into()), 1, b, false),
        ]
    );
}

/// A one-symbol-per-line extractor for a package-scoped language the store
/// knows nothing about (the shape of Go, issue #149): `type X ...` is a
/// struct `X`, `func X.m ...` is a method `m` whose owner hint names `X`,
/// declared possibly in another file of the same directory.
pub(crate) struct PkgToy;

/// What [`PkgToy`] extracts from `src`.
pub(crate) fn pkg_extraction(src: &str) -> Extraction {
    // Lines are distinct within a file, so the first match is the line.
    let mut symbols = Vec::new();
    for line in src.lines() {
        let body = line.trim_end();
        if body.is_empty() {
            continue;
        }
        let span = span_of(src, body);
        let mut w = body.split_whitespace();
        match (w.next(), w.next()) {
            (Some("type"), Some(n)) => symbols.push(SymbolDecl::new(
                n,
                SymbolKind::Type,
                Some("struct".into()),
                span,
            )),
            (Some("func"), Some(n)) => {
                if let Some((o, m)) = n.split_once('.') {
                    symbols.push(
                        SymbolDecl::new(m, SymbolKind::Method, Some("method".into()), span)
                            .with_owner(o),
                    );
                }
            }
            _ => {}
        }
    }
    Extraction {
        has_errors: false,
        symbols,
        tokens: tokenize(src),
    }
}

impl Extractor for PkgToy {
    fn language(&self) -> &str {
        "pkgtoy"
    }
    fn version(&self) -> String {
        "pkgtoy-1".into()
    }
    fn extensions(&self) -> &[&str] {
        &["ptoy"]
    }
    fn extract(&self, source: &str) -> Extraction {
        pkg_extraction(source)
    }
}

/// The [`PkgToy`] files of `owner_hint_sibling_files` and the differential
/// seed: methods in `pkg/a.ptoy` on types declared in sibling files.
pub(crate) const PKG_FILES: &[(&str, &str)] = &[
    ("pkg/a.ptoy", "func P.m foo\nfunc Q.n foo\n"),
    ("pkg/b.ptoy", "type P foo\n"),
    // A second `P` later in path order: `b.ptoy` wins.
    ("pkg/z.ptoy", "type P\n"),
    // `Q` only outside the directory: another directory, a subdirectory.
    ("other/c.ptoy", "type Q\n"),
    ("pkg/sub/d.ptoy", "type Q\n"),
];

/// Issue #149: under the class grain, an owner hint that names no type in
/// its own file resolves to a type of that name in another file of the same
/// repo, directory and language (the first by path), and the row is that
/// type's, in that file. Other directories, subdirectories, repos and
/// languages never match; the kind filter applies; limits cut the full
/// answer; a replace moves the row; and the order the files were indexed in
/// (separate batches, method file first) does not matter.
fn owner_hint_sibling_files(h: &Harness) {
    let s = (h.open)(vec![Box::new(PkgToy)]).expect("open store");
    let batch = |s: &dyn Store, repo: &str, files: &[(&str, &str)], lang: Option<&str>| {
        let fs: Vec<BatchFile<'_>> = files
            .iter()
            .map(|(p, b)| BatchFile {
                path: p,
                bytes: b.as_bytes(),
                language: lang,
                ..Default::default()
            })
            .collect();
        let r = s
            .index_batch("o", repo, &fs, IndexOptions::default())
            .unwrap();
        assert!(r.iter().all(|r| r.is_ok()), "{r:?}");
    };
    // The method file first, in a batch of its own.
    batch(&*s, "r", &PKG_FILES[..1], None);
    batch(&*s, "r", &PKG_FILES[1..], None);
    // `Q` in another repo, and in the same directory but another language.
    batch(&*s, "r2", &[("pkg/q.ptoy", "type Q\n")], None);
    let other_lang = pkg_extraction("type Q\n");
    s.ingest_file("o", "r", "pkg/q.txt", "otherlang", &other_lang)
        .unwrap();
    type Row = (Option<String>, Option<String>, usize, Option<Span>, bool);
    let rows = |s: &dyn Store, q: &Query| -> Vec<Row> {
        s.search(q)
            .unwrap()
            .into_iter()
            .map(|h| (h.file, h.symbol, h.count, h.span, h.no_matching_symbol))
            .collect()
    };
    let b_src = PKG_FILES[1].1;
    let p_b = Some(span_of(b_src, "type P foo"));
    let mut q = Query::new("foo");
    q.grain = Grain::Class;
    q.repo = Some("r".into());
    let want: Vec<Row> = vec![
        // `n` on `Q`: no `Q` in the directory.
        (Some("pkg/a.ptoy".into()), None, 1, None, true),
        // `m` on `P` (from a.ptoy) and the token inside `P` itself.
        (Some("pkg/b.ptoy".into()), Some("P".into()), 2, p_b, false),
    ];
    assert_eq!(rows(&*s, &q), want);
    let hit = &s.search(&q).unwrap()[1];
    assert_eq!(hit.language.as_deref(), Some("pkgtoy"));
    assert_eq!(hit.symbol_kind, Some(SymbolKind::Type));
    for n in 0..=3 {
        q.limit = Some(n);
        assert_eq!(rows(&*s, &q), want[..n.min(want.len())], "limit {n}");
    }
    q.limit = None;
    q.offset = Some(1);
    assert_eq!(rows(&*s, &q), want[1..]);
    q.offset = None;
    // The kind filter applies to the sibling type.
    q.symbol_kind = Some("struct".into());
    assert_eq!(rows(&*s, &q), want);
    q.symbol_kind = Some("interface".into());
    assert_eq!(
        rows(&*s, &q),
        [
            (Some("pkg/a.ptoy".into()), None, 2, None, true),
            (Some("pkg/b.ptoy".into()), None, 1, None, true),
        ]
    );
    q.symbol_kind = None;
    // Other grains ignore the hint.
    q.grain = Grain::Method;
    assert!(rows(&*s, &q)
        .iter()
        .all(|r| r.0.as_deref() != Some("pkg/b.ptoy") || r.1.is_none()));
    q.grain = Grain::Class;
    // Replacing b.ptoy without `P` moves the row to the next `P`.
    batch(&*s, "r", &[("pkg/b.ptoy", "type R foo\n")], None);
    let z = Some(span_of(PKG_FILES[2].1, "type P"));
    assert_eq!(
        rows(&*s, &q),
        [
            (Some("pkg/a.ptoy".into()), None, 1, None, true),
            (
                Some("pkg/b.ptoy".into()),
                Some("R".into()),
                1,
                Some(span_of("type R foo\n", "type R foo")),
                false
            ),
            (Some("pkg/z.ptoy".into()), Some("P".into()), 1, z, false),
        ]
    );
    // Survives a reopen.
    drop(s);
    let s = (h.open)(vec![Box::new(PkgToy)]).expect("reopen store");
    assert_eq!(rows(&*s, &q).len(), 3);

    // A limit met before the last file must not stop the walk: `m` in
    // the last file rolls up to `P` in the first, which holds no hit.
    batch(
        &*s,
        "r3",
        &[
            ("d/a.ptoy", "type P\n"),
            ("d/b.ptoy", "type R foo\n"),
            ("d/c.ptoy", "func P.m foo\n"),
            ("e/x.ptoy", "type S foo\n"),
        ],
        None,
    );
    q.repo = Some("r3".into());
    let full = rows(&*s, &q);
    assert_eq!(
        full.iter()
            .map(|r| (r.0.clone().unwrap(), r.1.clone().unwrap(), r.2))
            .collect::<Vec<_>>(),
        [
            ("d/a.ptoy".to_string(), "P".to_string(), 1),
            ("d/b.ptoy".to_string(), "R".to_string(), 1),
            ("e/x.ptoy".to_string(), "S".to_string(), 1),
        ]
    );
    for n in 0..=4 {
        q.limit = Some(n);
        assert_eq!(rows(&*s, &q), full[..n.min(full.len())], "r3 limit {n}");
        q.limit = Some(1);
        q.offset = Some(n);
        assert_eq!(
            rows(&*s, &q),
            full[n.min(full.len())..(n + 1).min(full.len())],
            "r3 offset {n}"
        );
        q.offset = None;
    }
    q.limit = None;

    // A same-file type the kind filter rejects is no match: the sibling
    // search does not run past it.
    let mut own = pkg_extraction("type P\nfunc P.m foo\n");
    own.symbols[0].lang_kind = Some("interface".into());
    s.ingest_file("o", "r4", "k/a.ptoy", "pkgtoy", &own)
        .unwrap();
    s.ingest_file("o", "r4", "k/b.ptoy", "pkgtoy", &pkg_extraction("type P\n"))
        .unwrap();
    q.repo = Some("r4".into());
    q.symbol_kind = Some("struct".into());
    assert_eq!(
        rows(&*s, &q),
        [(Some("k/a.ptoy".into()), None, 1, None, true)]
    );
    q.symbol_kind = None;

    // Issue #201: a cut-off path holding a byte below '/' ('-' and '.').
    // `d-a.ptoy` sorts before every `d/...` path, so with the cut there
    // the `d/` files are skipped, while the root file `z.ptoy` (its
    // directory "" sorts before the cut) is read and keys its row under
    // `a.ptoy`. Run unfiltered and with a kind filter that accepts every
    // type (the filtered walk also checks the unfiltered owner, issue #201).
    batch(
        &*s,
        "r5",
        &[
            (
                "a.ptoy", "type P
",
            ),
            (
                "d-a.ptoy",
                "type R foo
",
            ),
            (
                "d.ptoy",
                "type S foo
",
            ),
            (
                "d/a.ptoy",
                "type Q foo
",
            ),
            (
                "d/b.ptoy",
                "func Q.n foo
func Q.k foo
",
            ),
            (
                "z.ptoy",
                "func P.m foo
func P.j foo
",
            ),
        ],
        None,
    );
    q.repo = Some("r5".into());
    for kind in [None, Some("struct")] {
        q.symbol_kind = kind.map(Into::into);
        let full = rows(&*s, &q);
        assert_eq!(
            full.iter()
                .map(|r| (r.0.clone().unwrap(), r.1.clone().unwrap(), r.2))
                .collect::<Vec<_>>(),
            [
                ("a.ptoy".to_string(), "P".to_string(), 2),
                ("d-a.ptoy".to_string(), "R".to_string(), 1),
                ("d.ptoy".to_string(), "S".to_string(), 1),
                ("d/a.ptoy".to_string(), "Q".to_string(), 3),
            ],
            "r5 kind {kind:?}"
        );
        for n in 0..=5 {
            q.limit = Some(n);
            assert_eq!(rows(&*s, &q), full[..n.min(full.len())], "r5 limit {n}");
            q.limit = Some(1);
            q.offset = Some(n);
            assert_eq!(
                rows(&*s, &q),
                full[n.min(full.len())..(n + 1).min(full.len())],
                "r5 offset {n}"
            );
            q.offset = None;
        }
        q.limit = None;
    }
    q.symbol_kind = None;

    // Issue #201: the unfiltered-owner cache is per file. `x/a.ptoy` holds
    // a `P` the kind filter rejects (no match, no sibling search), while
    // `y/c.ptoy` has no `P` of its own and resolves to `y/b.ptoy`'s.
    let iface = |src: &str| {
        let mut e = pkg_extraction(src);
        e.symbols[0].lang_kind = Some("interface".into());
        e
    };
    s.ingest_file(
        "o",
        "r6",
        "x/a.ptoy",
        "pkgtoy",
        &iface("type P\nfunc P.m foo\n"),
    )
    .unwrap();
    s.ingest_file("o", "r6", "y/b.ptoy", "pkgtoy", &pkg_extraction("type P\n"))
        .unwrap();
    s.ingest_file(
        "o",
        "r6",
        "y/c.ptoy",
        "pkgtoy",
        &pkg_extraction("func P.n foo\n"),
    )
    .unwrap();
    q.repo = Some("r6".into());
    q.symbol_kind = Some("struct".into());
    assert_eq!(
        rows(&*s, &q),
        [
            (Some("x/a.ptoy".into()), None, 1, None, true),
            (
                Some("y/b.ptoy".into()),
                Some("P".into()),
                1,
                Some(span_of("type P\n", "type P")),
                false
            ),
        ]
    );

    // Issue #201: a second method on the same rejected owner hits the
    // cache and must still be no match (not a sibling resolution).
    s.ingest_file(
        "o",
        "r7",
        "k/a.ptoy",
        "pkgtoy",
        &iface("type P\nfunc P.m foo\nfunc P.j foo\n"),
    )
    .unwrap();
    s.ingest_file("o", "r7", "k/b.ptoy", "pkgtoy", &pkg_extraction("type P\n"))
        .unwrap();
    q.repo = Some("r7".into());
    assert_eq!(
        rows(&*s, &q),
        [(Some("k/a.ptoy".into()), None, 2, None, true)]
    );
    q.symbol_kind = None;
}

// --- ADR 0007: source encodings (epic story 41) ---

/// A PNG header: NULs, no BOM, not UTF-16, so binary (ADR 0007 C5).
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

/// The shared identifiers every encoded fixture carries (ADR 0007 C9).
const ENC_ID: &str = "CustomerId";
const ENC_LATIN: &str = "café";
const ENC_CJK: &str = "日本";

fn utf16(text: &str, big_endian: bool, bom: bool) -> Vec<u8> {
    let units = bom
        .then_some(0xFEFF_u16)
        .into_iter()
        .chain(text.encode_utf16());
    if big_endian {
        units.flat_map(u16::to_be_bytes).collect()
    } else {
        units.flat_map(u16::to_le_bytes).collect()
    }
}

fn legacy(text: &str, e: &'static encoding_rs::Encoding) -> Vec<u8> {
    let (bytes, _, unmappable) = e.encode(text);
    assert!(!unmappable, "{} cannot encode {text:?}", e.name());
    bytes.into_owned()
}

/// One encoded fixture: its path, raw bytes, the hint to send, and what the
/// store must record and decode (ADR 0007 C1, C3, C6).
struct EncFixture {
    path: &'static str,
    bytes: Vec<u8>,
    hint: Option<&'static encoding_rs::Encoding>,
    /// The WHATWG name recorded on the File node (`None`: UTF-8).
    encoding: Option<&'static str>,
    decoded: String,
    ids: &'static [&'static str],
}

/// UTF-8, UTF-16LE (BOM), UTF-16BE (BOM-less, sniffed), windows-1252 and
/// Shift_JIS (auto-detected), and a windows-1252 file sent with a hint: the
/// same identifiers in each (Latin only in windows-1252, CJK only in
/// Shift_JIS, which cannot encode the other).
fn enc_fixtures() -> Vec<EncFixture> {
    let both = format!("{ENC_ID} {ENC_LATIN} {ENC_CJK}\n");
    let latin = format!(
        "// Kundennummer für das Café: crème brûlée, naïve résumé, déjà vu, à la carte\n{ENC_ID} {ENC_LATIN}\n"
    );
    let cjk =
        format!("// 顧客番号のクラスです。日本語のコメントを含みます。\n{ENC_ID} {ENC_CJK}\n");
    let fx = |path, bytes, hint, encoding, decoded: &str, ids| EncFixture {
        path,
        bytes,
        hint,
        encoding,
        decoded: decoded.to_string(),
        ids,
    };
    vec![
        fx(
            "u8.toy",
            both.clone().into_bytes(),
            None,
            None,
            &both,
            &[ENC_ID, ENC_LATIN, ENC_CJK],
        ),
        fx(
            "le.toy",
            utf16(&both, false, true),
            None,
            Some("UTF-16LE"),
            &format!("\u{feff}{both}"),
            &[ENC_ID, ENC_LATIN, ENC_CJK],
        ),
        fx(
            "be.toy",
            utf16(&both, true, false),
            None,
            Some("UTF-16BE"),
            &both,
            &[ENC_ID, ENC_LATIN, ENC_CJK],
        ),
        fx(
            "w1252.toy",
            legacy(&latin, encoding_rs::WINDOWS_1252),
            None,
            Some("windows-1252"),
            &latin,
            &[ENC_ID, ENC_LATIN],
        ),
        fx(
            "sjis.toy",
            legacy(&cjk, encoding_rs::SHIFT_JIS),
            None,
            Some("Shift_JIS"),
            &cjk,
            &[ENC_ID, ENC_CJK],
        ),
        fx(
            "hinted.toy",
            legacy(
                &format!("{ENC_ID} {ENC_LATIN}\n"),
                encoding_rs::WINDOWS_1252,
            ),
            Some(encoding_rs::WINDOWS_1252),
            Some("windows-1252"),
            &format!("{ENC_ID} {ENC_LATIN}\n"),
            &[ENC_ID, ENC_LATIN],
        ),
    ]
}

/// The stored File node of `org/repo/path`.
fn file_node(s: &dyn Store, stats: &crate::IngestStats) -> Node {
    let f = s.get(stats.file_id).unwrap().expect("file node");
    assert_eq!(f.kind, NodeKind::File);
    f
}

/// Every stored token of `path` is exactly what the tokenizer gives for the
/// decoded text (text, byte range, line, column, class), and its byte range
/// slices that text out of the decoded source (ADR 0007 C1).
fn assert_exact_against_decoded(s: &dyn Store, repo: &str, path: &str, decoded: &str) {
    let stored: Vec<_> = s
        .file_tokens("o", repo, path)
        .unwrap()
        .expect("file stored")
        .into_iter()
        .map(|n| (n.name, n.span.expect("token span"), n.token_class))
        .collect();
    let want: Vec<_> = tokenize(decoded)
        .into_iter()
        .map(|t| (t.text, t.span, Some(t.class)))
        .collect();
    assert_eq!(stored, want, "{repo}/{path}: tokens of the decoded text");
    for (text, span, _) in &stored {
        assert_eq!(
            &decoded[span.start as usize..span.end as usize],
            text,
            "{repo}/{path}"
        );
    }
    // The toy extractor's one symbol spans the decoded body.
    let mut q = SymbolQuery::new("whole");
    q.repo = Some(repo.into());
    q.file = Some(path.into());
    let hits = s.search_symbols(&q).unwrap();
    assert_eq!(hits.len(), 1, "{repo}/{path}: {hits:?}");
    assert_eq!(
        hits[0].span,
        Some(span_of(decoded, decoded.trim_end())),
        "{repo}/{path}: symbol span"
    );
}

/// Encoded files through every write entry point (`index_bytes_opts`,
/// `index_batch`, `prepare` + `index_prepared`) are decoded the same way:
/// the File node records `encoding` (absent for UTF-8) and `lossy`, tokens
/// and symbols are exact against the decoded text, the fingerprint carries
/// the encoding suffix for non-UTF-8 files only, and the same identifiers
/// match across encodings (ADR 0007 C1, C2, C6, C7, C9).
fn encoded_files(h: &Harness) {
    let s = (h.open)(vec![Box::new(ToyExtractor)]).expect("open store");
    let fixtures = enc_fixtures();
    let mut fingerprints = Vec::new();
    for fx in &fixtures {
        let opts = IndexOptions {
            encoding: fx.hint,
            ..Default::default()
        };
        let one = s
            .index_bytes_opts("o", "single", fx.path, &fx.bytes, None, None, opts.clone())
            .unwrap();
        let file = BatchFile {
            path: fx.path,
            bytes: &fx.bytes,
            encoding: fx.hint,
            ..Default::default()
        };
        let batch = s
            .index_batch("o", "batch", &[file], IndexOptions::default())
            .unwrap()
            .remove(0)
            .unwrap();
        let prepared = prepare_all(&*s, "prepared", &[file], IndexOptions::default());
        let prepared = s
            .index_prepared("o", "prepared", prepared, IndexOptions::default())
            .unwrap()
            .remove(0)
            .unwrap();
        let mut seen = Vec::new();
        for (repo, st) in [("single", &one), ("batch", &batch), ("prepared", &prepared)] {
            assert_eq!(st.language, "toylang", "{repo}/{}", fx.path);
            let f = file_node(&*s, st);
            assert_eq!(f.encoding.as_deref(), fx.encoding, "{repo}/{}", fx.path);
            assert!(
                !f.lossy,
                "{repo}/{}: auto and fitting hints are never lossy",
                fx.path
            );
            let fp = f.fingerprint.clone().expect("fingerprint");
            match fx.encoding {
                None => assert!(!fp.contains("|enc="), "{fp}"),
                Some(name) => assert!(
                    fp.ends_with(&format!(
                        "|enc={name}@{}",
                        graph_core::encoding::DECODER_VERSION
                    )),
                    "{fp}"
                ),
            }
            assert_exact_against_decoded(&*s, repo, fx.path, &fx.decoded);
            seen.push(fp);
        }
        assert!(
            seen.iter().all(|fp| *fp == seen[0]),
            "{}: every write path fingerprints alike: {seen:?}",
            fx.path
        );
        fingerprints.push(seen.remove(0));
        // Unchanged bytes and hint: a no-op on every path.
        let again = s
            .index_bytes_opts("o", "single", fx.path, &fx.bytes, None, None, opts.clone())
            .unwrap();
        assert!(again.unchanged, "{}", fx.path);
    }
    // One search per identifier finds every file that holds it, whatever
    // its source encoding (ADR 0007 C9).
    for id in [ENC_ID, ENC_LATIN, ENC_CJK] {
        let mut q = Query::new(id);
        q.repo = Some("single".into());
        q.grain = Grain::File;
        let mut files: Vec<String> = s
            .search(&q)
            .unwrap()
            .into_iter()
            .filter_map(|h| h.file)
            .collect();
        files.sort();
        let mut want: Vec<String> = fixtures
            .iter()
            .filter(|fx| fx.ids.contains(&id))
            .map(|fx| fx.path.to_string())
            .collect();
        want.sort();
        assert_eq!(files, want, "search {id}");
    }
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// Hints, BOMs, lossy decodes, `strict_encoding`, binary files and language
/// detection on the decoded text behave the same on every backend (ADR 0007
/// C3, C5, C7, C8).
fn encoding_hint_strict_and_binary(h: &Harness) {
    let s = open(h);
    let meta = |st: &crate::IngestStats| {
        let f = file_node(&*s, st);
        (f.encoding, f.lossy, f.fingerprint.unwrap_or_default())
    };
    let hinted = |e: &'static encoding_rs::Encoding, strict: bool| IndexOptions {
        encoding: Some(e),
        strict_encoding: strict,
        ..Default::default()
    };
    // A BOM wins over a hint: still UTF-16LE, U+FEFF kept.
    let le = utf16("alpha beta\n", false, true);
    let st = s
        .index_bytes_opts(
            "o",
            "r",
            "bom.txt",
            &le,
            None,
            None,
            hinted(encoding_rs::WINDOWS_1252, true),
        )
        .unwrap();
    assert_eq!(meta(&st).0.as_deref(), Some("UTF-16LE"));
    let toks = s.file_tokens("o", "r", "bom.txt").unwrap().unwrap();
    assert_eq!(toks[0].name, "alpha");
    assert_eq!(
        toks[0].span.unwrap().start,
        3,
        "U+FEFF (3 bytes) stays first"
    );

    // A hint that does not fit the bytes: lossy, recorded and fingerprinted.
    let latin = legacy("caf\u{e9} au lait\n", encoding_rs::WINDOWS_1252);
    let st = s
        .index_bytes_opts(
            "o",
            "r",
            "lossy.txt",
            &latin,
            None,
            None,
            hinted(encoding_rs::UTF_8, false),
        )
        .unwrap();
    let (enc, lossy, fp) = meta(&st);
    assert_eq!((enc, lossy), (None, true), "lossy UTF-8");
    assert!(
        fp.ends_with(&format!(
            "|enc=UTF-8+lossy@{}",
            graph_core::encoding::DECODER_VERSION
        )),
        "{fp}"
    );
    let toks = s.file_tokens("o", "r", "lossy.txt").unwrap().unwrap();
    assert!(toks.iter().any(|t| t.name.contains('\u{fffd}')), "{toks:?}");
    // The same bytes auto-detected: windows-1252, not lossy, and a
    // different fingerprint, so the file is re-indexed (not unchanged).
    let st = s.index_bytes("o", "r", "lossy.txt", &latin, None).unwrap();
    assert!(!st.unchanged && st.replaced, "a changed decode re-indexes");
    let (enc, lossy, fp2) = meta(&st);
    assert_eq!((enc.as_deref(), lossy), (Some("windows-1252"), false));
    assert_ne!(fp, fp2);
    assert_eq!(s.search(&Query::new("caf\u{e9}")).unwrap().len(), 1);
    assert!(
        s.index_bytes("o", "r", "lossy.txt", &latin, None)
            .unwrap()
            .unchanged
    );

    // strict_encoding refuses a lossy decode and stores nothing: today's
    // `NotUtf8` for UTF-8, a typed `StrictEncoding` naming the encoding
    // otherwise (#180: no message matching, on any backend).
    for (path, bytes, e) in [
        ("s1.txt", latin.clone(), encoding_rs::UTF_8),
        ("s2.txt", b"ok \x82".to_vec(), encoding_rs::SHIFT_JIS),
    ] {
        let r = s.index_bytes_opts("o", "r", path, &bytes, None, None, hinted(e, true));
        match (&r, e == encoding_rs::UTF_8) {
            (Err(StoreError::NotUtf8(m)), true) => assert!(m.contains(path), "{m}"),
            (
                Err(StoreError::StrictEncoding {
                    path: p,
                    encoding: enc,
                }),
                false,
            ) => assert_eq!((p.as_str(), enc.as_str()), (path, "Shift_JIS")),
            _ => panic!("{path}: {r:?}"),
        }
        assert!(crate::is_strict_encoding_refusal(r.as_ref().unwrap_err()));
        assert!(s.file_tokens("o", "r", path).unwrap().is_none());
    }
    // Strict in a batch is per file: the others are stored.
    let files = [
        BatchFile {
            path: "b1.txt",
            bytes: &latin,
            encoding: Some(encoding_rs::UTF_8),
            strict_encoding: true,
            ..Default::default()
        },
        BatchFile {
            path: "b2.txt",
            bytes: b"plain words\n",
            strict_encoding: true,
            ..Default::default()
        },
        BatchFile {
            path: "b3.png",
            bytes: PNG,
            ..Default::default()
        },
        BatchFile {
            path: "b4.txt",
            bytes: &le,
            ..Default::default()
        },
    ];
    let out = s
        .index_batch("o", "r", &files, IndexOptions::default())
        .unwrap();
    assert!(matches!(&out[0], Err(StoreError::NotUtf8(_))), "{out:?}");
    assert!(out[1].is_ok() && out[3].is_ok(), "{out:?}");
    assert!(
        matches!(&out[2], Err(StoreError::Binary(m)) if m.contains("b3.png")),
        "{out:?}"
    );
    // A batch's non-UTF-8 strict refusal is typed too, in its own slot.
    let sjis = [
        BatchFile {
            path: "b5.txt",
            bytes: b"ok \x82",
            encoding: Some(encoding_rs::SHIFT_JIS),
            strict_encoding: true,
            ..Default::default()
        },
        BatchFile {
            path: "b6.txt",
            bytes: b"fine\n",
            ..Default::default()
        },
    ];
    let out = s
        .index_batch("o", "r", &sjis, IndexOptions::default())
        .unwrap();
    assert!(
        matches!(&out[0], Err(StoreError::StrictEncoding { path, encoding })
            if path == "b5.txt" && encoding == "Shift_JIS"),
        "{out:?}"
    );
    assert!(out[1].is_ok(), "{out:?}");
    let prepared = prepare_all(&*s, "r", &files[2..3], IndexOptions::default());
    let out = s
        .index_prepared("o", "r", prepared, IndexOptions::default())
        .unwrap();
    assert!(matches!(&out[0], Err(StoreError::Binary(_))), "{out:?}");
    assert!(matches!(
        s.index_bytes("o", "r", "img.png", PNG, None),
        Err(StoreError::Binary(_))
    ));
    // An explicit UTF-16 hint makes a NUL-bearing file text.
    let odd = utf16("x\0y\n", false, false);
    assert!(matches!(
        s.index_bytes("o", "r", "odd.txt", &odd, None),
        Err(StoreError::Binary(_))
    ));
    let st = s
        .index_bytes_opts(
            "o",
            "r",
            "odd.txt",
            &odd,
            None,
            None,
            hinted(encoding_rs::UTF_16LE, false),
        )
        .unwrap();
    assert_eq!(meta(&st).0.as_deref(), Some("UTF-16LE"));
    assert!(s.file_tokens("o", "r", "img.png").unwrap().is_none());
    assert!(s.file_tokens("o", "r", "b3.png").unwrap().is_none());

    // The language is detected from the decoded text: a UTF-16 script's
    // shebang is seen, BOM or not.
    for (path, bom) in [("tool", true), ("tool2", false)] {
        let st = s
            .index_bytes(
                "o",
                "r",
                path,
                &utf16("#!/usr/bin/env python3\nprint(1)\n", false, bom),
                None,
            )
            .unwrap();
        assert_eq!(st.language, "python", "{path}");
    }
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// Encodings are visible on every read (ADR 0007 C8, epic story 43):
/// `describe` counts non-UTF-8 files per encoding and lossy files per repo
/// (from the catalog, kept in step with replace and prune, and equal to the
/// reference scan); `IngestStats`, `search` hits and `search_symbols` hits
/// carry the file's `encoding`/`lossy` (absent for UTF-8, and on repo and
/// org rows).
fn encoding_exposure(h: &Harness) {
    let s = (h.open)(vec![Box::new(ToyExtractor)]).expect("open store");
    let dir = Some(ORIGIN_DIRECTORY);
    let mut expect_enc = BTreeMap::new();
    for fx in enc_fixtures() {
        let opts = IndexOptions {
            encoding: fx.hint,
            ..Default::default()
        };
        let st = s
            .index_bytes_opts("o", "r", fx.path, &fx.bytes, None, dir, opts)
            .unwrap();
        assert_eq!(st.encoding.as_deref(), fx.encoding, "{}", fx.path);
        assert!(!st.lossy, "{}", fx.path);
        if let Some(e) = fx.encoding {
            *expect_enc.entry(e.to_string()).or_insert(0usize) += 1;
        }
    }
    // A lossy UTF-8 file: lossy, no encoding.
    let latin = legacy("caf\u{e9} lossyword\n", encoding_rs::WINDOWS_1252);
    let utf8_hint = IndexOptions {
        encoding: Some(encoding_rs::UTF_8),
        ..Default::default()
    };
    let st = s
        .index_bytes_opts("o", "r", "lossy.toy", &latin, None, dir, utf8_hint)
        .unwrap();
    assert_eq!((st.encoding.as_deref(), st.lossy), (None, true));
    // An unchanged re-index reports the stored encoding too.
    let le = utf16("again\n", false, true);
    s.index_bytes_opts(
        "o",
        "r",
        "again.toy",
        &le,
        None,
        dir,
        IndexOptions::default(),
    )
    .unwrap();
    let again = s
        .index_bytes_opts(
            "o",
            "r",
            "again.toy",
            &le,
            None,
            dir,
            IndexOptions::default(),
        )
        .unwrap();
    assert!(again.unchanged);
    assert_eq!(again.encoding.as_deref(), Some("UTF-16LE"));
    *expect_enc.entry("UTF-16LE".to_string()).or_insert(0) += 1;
    // Another repo stays separate and all UTF-8.
    s.index_bytes("o", "plain", "a.toy", b"plain\n", None)
        .unwrap();

    let check = |enc: &BTreeMap<String, usize>, lossy: usize, files: usize| {
        let d = s.describe(None, None).unwrap();
        assert_eq!(
            d,
            s.describe_by_scan(None, None).unwrap(),
            "catalog vs scan"
        );
        let r = d.iter().find(|i| i.repo == "r").expect("repo r");
        assert_eq!((&r.encodings, r.lossy, r.files), (enc, lossy, files));
        let p = d.iter().find(|i| i.repo == "plain").expect("repo plain");
        assert!(p.encodings.is_empty() && p.lossy == 0, "{p:?}");
        let scoped = s.describe(Some("o"), Some("r")).unwrap();
        assert_eq!(scoped, s.describe_by_scan(Some("o"), Some("r")).unwrap());
        assert_eq!(scoped[0].encodings, *enc);
    };
    let n = enc_fixtures().len() + 2;
    check(&expect_enc, 1, n);

    // Search hits carry their file's encoding at file-level grains.
    let mut q = Query::new(ENC_ID);
    q.repo = Some("r".into());
    for grain in [Grain::Token, Grain::Symbol, Grain::File] {
        q.grain = grain;
        let hits = s.search(&q).unwrap();
        assert!(!hits.is_empty());
        for hit in &hits {
            let want = enc_fixtures()
                .into_iter()
                .find(|f| Some(f.path) == hit.file.as_deref())
                .expect("fixture")
                .encoding;
            assert_eq!(hit.encoding.as_deref(), want, "{grain:?} {hit:?}");
            assert!(!hit.lossy);
        }
    }
    for grain in [Grain::Repo, Grain::Org] {
        q.grain = grain;
        for hit in s.search(&q).unwrap() {
            assert!(hit.encoding.is_none() && !hit.lossy, "{hit:?}");
        }
    }
    let hits = s.search(&Query::new("lossyword")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].encoding.as_deref(), hits[0].lossy), (None, true));
    // Symbol hits too.
    let mut sq = SymbolQuery::new("whole");
    sq.repo = Some("r".into());
    for hit in s.search_symbols(&sq).unwrap() {
        let (enc, lossy) = match hit.file.as_str() {
            "lossy.toy" => (None, true),
            "again.toy" => (Some("UTF-16LE"), false),
            p => (
                enc_fixtures()
                    .into_iter()
                    .find(|f| f.path == p)
                    .expect("fixture")
                    .encoding,
                false,
            ),
        };
        assert_eq!(
            (hit.encoding.as_deref(), hit.lossy),
            (enc, lossy),
            "{hit:?}"
        );
    }

    // Replacing a file moves its count; pruning removes it.
    s.index_bytes_opts(
        "o",
        "r",
        "lossy.toy",
        b"now utf8\n",
        None,
        dir,
        IndexOptions::default(),
    )
    .unwrap();
    check(&expect_enc, 0, n);
    s.index_bytes_opts(
        "o",
        "r",
        "sjis.toy",
        b"now utf8\n",
        None,
        dir,
        IndexOptions::default(),
    )
    .unwrap();
    expect_enc.remove("Shift_JIS");
    check(&expect_enc, 0, n);
    let keep: HashSet<String> = ["u8.toy", "lossy.toy", "sjis.toy", "be.toy"]
        .into_iter()
        .map(String::from)
        .collect();
    s.prune_files("o", "r", &keep, false).unwrap();
    let only_be: BTreeMap<String, usize> = [("UTF-16BE".to_string(), 1)].into();
    check(&only_be, 0, keep.len());
}

/// A batch-level `IndexOptions::encoding` is the hint of every file without
/// its own (ADR 0007 C8), on `index_batch` and on `prepare`; a file's own
/// hint wins. A `utf-8`-hinted lossy file lists with `lossy` and no
/// `encoding` (absent means UTF-8).
fn batch_level_encoding_hint(h: &Harness) {
    let s = open(h);
    let latin = legacy("caf\u{e9} au lait\n", encoding_rs::WINDOWS_1252);
    let opts = IndexOptions {
        encoding: Some(encoding_rs::UTF_8),
        ..Default::default()
    };
    let files = [
        BatchFile {
            path: "batch.txt",
            bytes: &latin,
            ..Default::default()
        },
        BatchFile {
            path: "own.txt",
            bytes: &latin,
            encoding: Some(encoding_rs::WINDOWS_1252),
            ..Default::default()
        },
    ];
    let out = s.index_batch("o", "r", &files, opts.clone()).unwrap();
    let prepared = prepare_all(&*s, "p", &files, opts.clone());
    let out2 = s.index_prepared("o", "p", prepared, opts.clone()).unwrap();
    for st in out.iter().chain(&out2) {
        let st = st.as_ref().unwrap();
        let f = file_node(&*s, st);
        if st.path == "batch.txt" {
            assert_eq!((f.encoding.as_deref(), f.lossy), (None, true), "{st:?}");
        } else {
            assert_eq!(
                (f.encoding.as_deref(), f.lossy),
                (Some("windows-1252"), false),
                "{st:?}"
            );
        }
    }
    // Listing the repo shows the lossy UTF-8 file as such.
    let repo = s
        .roots()
        .unwrap()
        .into_iter()
        .flat_map(|o| s.children(o.id).unwrap())
        .find(|r| r.name == "r")
        .unwrap();
    let listed = s.children(repo.id).unwrap();
    let lossy = listed.iter().find(|n| n.name == "batch.txt").unwrap();
    assert!(lossy.lossy && lossy.encoding.is_none(), "{lossy:?}");
    assert_eq!(
        s.describe(None, None).unwrap(),
        s.describe_by_scan(None, None).unwrap()
    );
}

/// Issue #246: a hot term over many files, at every grain and with and
/// without a class filter, paged with every limit and offset up to past the
/// end (so pages start and end inside a file and across file, repo and org
/// boundaries). Each page must be exactly that slice of the unpaged answer,
/// whatever shortcuts the walk takes.
fn hot_term_pages(h: &Harness) {
    let s = open(h);
    let src = "fn o() { foo(); foo }
fn p() { foo(); }
struct foo;
";
    let ex = Extraction {
        has_errors: false,
        symbols: vec![
            sym(
                "o",
                SymbolKind::Function,
                span_of(src, "fn o() { foo(); foo }"),
            ),
            sym("p", SymbolKind::Function, span_of(src, "fn p() { foo(); }")),
        ],
        tokens: tokenize(src),
    };
    for (o, r, f) in [
        ("b", "r", "z.rs"),
        ("a", "s", "a.rs"),
        ("a", "r", "m.rs"),
        ("a", "r", "d/b.rs"),
        ("a", "r", "d/a.rs"),
    ] {
        s.ingest_file(o, r, f, "rust", &ex).unwrap();
    }
    s.ingest_file(
        "a",
        "r",
        "c.zig",
        "zig",
        &plain(
            "foo foo foo
",
        ),
    )
    .unwrap();
    for grain in [
        Grain::Token,
        Grain::Symbol,
        Grain::Method,
        Grain::Class,
        Grain::File,
        Grain::Repo,
        Grain::Org,
    ] {
        for class in [
            None,
            Some(graph_core::TokenClass::Identifier),
            Some(graph_core::TokenClass::Keyword),
        ] {
            let mut q = Query::new("foo");
            q.grain = grain;
            q.class = class;
            let all = s.search(&q).unwrap();
            if class != Some(graph_core::TokenClass::Keyword) {
                assert!(!all.is_empty(), "{grain:?} {class:?}");
            }
            let n = all.len();
            for off in [None, Some(0), Some(1), Some(n / 2), Some(n), Some(n + 1)] {
                for lim in [None, Some(0), Some(1), Some(2), Some(n), Some(n + 1)] {
                    q.offset = off;
                    q.limit = lim;
                    let from = off.unwrap_or(0).min(n);
                    let to = lim.map_or(n, |l| from.saturating_add(l).min(n));
                    assert_eq!(
                        s.search(&q).unwrap()[..],
                        all[from..to],
                        "{grain:?} {class:?} offset {off:?} limit {lim:?}"
                    );
                }
            }
        }
    }
}

/// A file with the given symbols, `(name, kind, span text)`: each span is
/// the first occurrence of its text; tokens from the generic tokenizer.
fn decl_extraction(src: &str, syms: &[NamePosSym]) -> Extraction {
    Extraction {
        has_errors: false,
        symbols: syms
            .iter()
            .map(|s| sym(s.name, s.kind, span_of(src, &s.span)))
            .collect(),
        tokens: tokenize(src),
    }
}

/// A symbol of a [`name_pos_fixtures`] file and its expected declaration
/// position: the byte offset of `at` in the source (`None`: the span start).
struct NamePosSym {
    name: &'static str,
    kind: SymbolKind,
    span: String,
    at: Option<&'static str>,
}

fn nps(name: &'static str, kind: SymbolKind, span: &str, at: Option<&'static str>) -> NamePosSym {
    NamePosSym {
        name,
        kind,
        span: span.to_string(),
        at,
    }
}

/// ADR 0010 D3 fixtures: `(path, source, symbols)`.
fn name_pos_fixtures() -> Vec<(&'static str, String, Vec<NamePosSym>)> {
    use SymbolKind::{Constant, Type};
    // An attribute long enough that the symbol's span starts in one
    // checkpoint block and its name sits in a later one.
    let args: Vec<String> = (0..50).map(|i| format!("x{i}")).collect();
    let lead: String = (0..10).map(|i| format!("int p{i} = {i};\n")).collect();
    let big_decl = format!("[A({})]\npublic class Big {{ }}", args.join(", "));
    let big = format!("{lead}{big_decl}\n");
    vec![
        (
            // #269's sample: the declaration is line 2, the span starts on 1.
            "attr.cs",
            "[Serializable]\npublic class Shape { }\n".to_string(),
            vec![nps(
                "Shape",
                Type,
                "[Serializable]\npublic class Shape { }",
                Some("Shape {"),
            )],
        ),
        (
            // A string literal is not an identifier: line 2.
            "alias.cs",
            "[Alias(\"Shape\")]\nclass Shape { }\n".to_string(),
            vec![nps(
                "Shape",
                Type,
                "[Alias(\"Shape\")]\nclass Shape { }",
                Some("Shape {"),
            )],
        ),
        (
            // The documented first-match rule: the attribute's identifier.
            "same.cs",
            "[Shape]\nclass Shape { }\n".to_string(),
            vec![nps(
                "Shape",
                Type,
                "[Shape]\nclass Shape { }",
                Some("Shape]"),
            )],
        ),
        (
            "foo.cs",
            "[Foo(Shape)]\nclass Shape { }\n".to_string(),
            vec![nps(
                "Shape",
                Type,
                "[Foo(Shape)]\nclass Shape { }",
                Some("Shape)"),
            )],
        ),
        (
            // No attribute: the name token; a name not in the span: the
            // span start.
            "plain.cs",
            "class Plain { }\n  class Other { }\n".to_string(),
            vec![
                nps("Plain", Type, "class Plain { }", Some("Plain")),
                nps("Missing", Type, "class Other { }", None),
            ],
        ),
        (
            // An attributed enum member (story 55): span from `[Obsolete]`,
            // name at `Red`.
            "enum.cs",
            "enum Color {\n    [Obsolete] Red,\n}\n".to_string(),
            vec![
                nps(
                    "Color",
                    Type,
                    "enum Color {\n    [Obsolete] Red,\n}",
                    Some("Color"),
                ),
                nps("Red", Constant, "[Obsolete] Red", Some("Red")),
            ],
        ),
        (
            "big.cs",
            big,
            vec![nps("Big", Type, &big_decl, Some("Big"))],
        ),
    ]
}

/// ADR 0010 D3: symbol hits and symbolic search rows carry the declaration
/// (name) position, and the span is unchanged.
fn name_positions(h: &Harness) {
    let s = open(h);
    let fixtures = name_pos_fixtures();
    for (p, src, syms) in &fixtures {
        s.ingest_file("o", "r", p, "attrtoy", &decl_extraction(src, syms))
            .unwrap();
    }
    for (p, src, syms) in &fixtures {
        for want in syms {
            let span = span_of(src, &want.span);
            let pos = want.at.map_or(span, |at| span_of(src, at));
            let mut q = SymbolQuery::new(want.name);
            q.file = Some(p.to_string());
            let hits = s.search_symbols(&q).unwrap();
            let hit = hits
                .iter()
                .find(|h| h.span == Some(span))
                .unwrap_or_else(|| panic!("{p} {}: {hits:?}", want.name));
            let np = hit.name_pos.expect("name_pos");
            assert_eq!(
                (np.byte, np.line, np.col),
                (pos.start, pos.start_line, pos.start_col),
                "{p} {}",
                want.name
            );
        }
    }
    // #269: line 2, while the span still starts on line 1.
    let mut q = SymbolQuery::new("Shape");
    q.file = Some("attr.cs".into());
    let h = &s.search_symbols(&q).unwrap()[0];
    assert_eq!(h.span.unwrap().start_line, 1);
    assert_eq!(h.name_pos.unwrap().line, 2);
    // The symbolic grains carry it too; the token grain does not.
    for grain in [Grain::Symbol, Grain::Class] {
        let mut q = Query::new("Big");
        q.grain = grain;
        let rows = s.search(&q).unwrap();
        assert_eq!(rows.len(), 1, "{grain:?}: {rows:?}");
        let src = &fixtures.iter().find(|f| f.0 == "big.cs").unwrap().1;
        let at = span_of(src, "Big");
        let np = rows[0].name_pos.expect("name_pos");
        assert_eq!(
            (np.byte, np.line, np.col),
            (at.start, at.start_line, at.start_col)
        );
        assert_eq!(rows[0].span.unwrap().start_line, 11, "{grain:?}");
    }
    let mut q = Query::new("Red");
    q.grain = Grain::Symbol;
    let rows = s.search(&q).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].symbol.as_deref(), Some("Color::Red"));
    let np = rows[0].name_pos.unwrap();
    assert_eq!((np.line, np.col), (2, 16));
    assert_eq!(rows[0].span.unwrap().start_col, 5);
    q.grain = Grain::Token;
    assert!(s.search(&q).unwrap().iter().all(|h| h.name_pos.is_none()));
    q.grain = Grain::File;
    assert!(s.search(&q).unwrap().iter().all(|h| h.name_pos.is_none()));
}

/// One symbol per line, `class <name> {}`, each spanning its own line (ADR
/// 0010 D4 fixtures: the names are what matters).
fn line_symbols(names: &[&str]) -> (String, Extraction) {
    let src: String = names.iter().map(|n| format!("class {n} {{}}\n")).collect();
    let symbols = names
        .iter()
        .map(|n| {
            sym(
                n,
                SymbolKind::Type,
                span_of(&src, &format!("class {n} {{}}")),
            )
        })
        .collect();
    let ex = Extraction {
        has_errors: false,
        symbols,
        tokens: tokenize(&src),
    };
    (src, ex)
}

fn ingest_names(s: &dyn Store, org: &str, repo: &str, path: &str, names: &[&str]) {
    let (_, ex) = line_symbols(names);
    s.ingest_file(org, repo, path, "casetoy", &ex).unwrap();
}

fn symbol_rows(s: &dyn Store, pattern: &str, exact_case: bool) -> Vec<(String, String)> {
    let mut q = SymbolQuery::new(pattern);
    q.exact_case = exact_case;
    s.search_symbols(&q)
        .unwrap()
        .into_iter()
        .map(|h| (h.file, h.name))
        .collect()
}

/// Epic story 70: a symbol query loads file context only up to the file
/// that fills `offset + limit`. Every page, with or without org, repo and
/// file filters, must still equal the same slice of the unpaged answer,
/// which is in (org, repo, path, position) order whatever the ingest order,
/// for exact, prefix, infix and suffix patterns in both case modes.
fn symbol_pages_equal_slices(h: &Harness) {
    let s = open(h);
    // Ingested out of path order, across orgs and repos whose names sort
    // differently from their ingest order.
    for (org, repo, path) in [
        ("zorg", "b", "m/z.cs"),
        ("aorg", "zz", "b.cs"),
        ("aorg", "a", "z.cs"),
        ("zorg", "b", "a.cs"),
        ("aorg", "a", "a/b.cs"),
        ("aorg", "a", "a.cs"),
        ("morg", "a", "q.cs"),
    ] {
        ingest_names(
            &*s,
            org,
            repo,
            path,
            &["getWidget", "Handler", "GetHandler", "get"],
        );
    }
    let row = |h: crate::SymbolHit| (h.org, h.repo, h.file, h.name, h.span);
    for pattern in ["get", "get*", "*get*", "*handler", "*Handler*", "*"] {
        for exact_case in [false, true] {
            for (org, repo, file) in [
                (None, None, None),
                (Some("aorg"), None, None),
                (Some("aorg"), Some("a"), None),
                (None, Some("b"), None),
                (None, None, Some("a.cs")),
            ] {
                let mut q = SymbolQuery::new(pattern);
                q.exact_case = exact_case;
                q.org = org.map(Into::into);
                q.repo = repo.map(Into::into);
                q.file = file.map(Into::into);
                let all: Vec<_> = s.search_symbols(&q).unwrap().into_iter().map(row).collect();
                let mut sorted = all.clone();
                sorted.sort_by(|a, b| {
                    (&a.0, &a.1, &a.2, a.4.map(|s| s.start)).cmp(&(
                        &b.0,
                        &b.1,
                        &b.2,
                        b.4.map(|s| s.start),
                    ))
                });
                assert_eq!(all, sorted, "{pattern} exact={exact_case} order");
                for offset in 0..=all.len() + 1 {
                    for limit in [0, 1, 2, 3, 5, all.len() + 1] {
                        let mut p = q.clone();
                        p.offset = Some(offset);
                        p.limit = Some(limit);
                        let got: Vec<_> =
                            s.search_symbols(&p).unwrap().into_iter().map(row).collect();
                        let want: Vec<_> = all.iter().skip(offset).take(limit).cloned().collect();
                        assert_eq!(
                            got, want,
                            "{pattern} exact={exact_case} {org:?}/{repo:?}/{file:?} offset={offset} limit={limit}"
                        );
                    }
                }
            }
        }
    }
}

/// ADR 0010 D4 / story 57: case-insensitive lookup by default (ASCII only),
/// `exact_case` keeps today's answers, the literal `name\*` works in both
/// modes, and every symbol appears once, in today's order.
fn case_insensitive_symbols(h: &Harness) {
    let s = open(h);
    ingest_names(&*s, "o0", "r0", "z.cs", &["WidgetFactory"]);
    ingest_names(
        &*s,
        "o1",
        "r1",
        "a.cs",
        &["widGet", "Widget", "Gr\u{f6}\u{df}e", "Ptr*"],
    );
    ingest_names(&*s, "o1", "r1", "b.cs", &["WIDGET"]);
    let rows = |v: &[(&str, &str)]| -> Vec<(String, String)> {
        v.iter()
            .map(|(f, n)| (f.to_string(), n.to_string()))
            .collect()
    };
    let exact3 = rows(&[("a.cs", "widGet"), ("a.cs", "Widget"), ("b.cs", "WIDGET")]);
    // #269: `widget` finds `Widget`, and so do `WIDGET` and `wid*` forms.
    assert_eq!(symbol_rows(&*s, "widget", false), exact3);
    assert_eq!(symbol_rows(&*s, "WIDGET", false), exact3);
    let prefix4 = rows(&[
        ("z.cs", "WidgetFactory"),
        ("a.cs", "widGet"),
        ("a.cs", "Widget"),
        ("b.cs", "WIDGET"),
    ]);
    assert_eq!(symbol_rows(&*s, "WID*", false), prefix4);
    assert_eq!(symbol_rows(&*s, "wid*", false), prefix4);
    // Once each, in org/repo/path then stream order, with a limit and offset.
    let mut q = SymbolQuery::new("wId*");
    q.offset = Some(1);
    q.limit = Some(2);
    let page: Vec<_> = s
        .search_symbols(&q)
        .unwrap()
        .into_iter()
        .map(|h| (h.file, h.name))
        .collect();
    assert_eq!(page, prefix4[1..3].to_vec());
    // exact_case: today's answers.
    assert!(symbol_rows(&*s, "widget", true).is_empty());
    assert_eq!(
        symbol_rows(&*s, "Widget", true),
        rows(&[("a.cs", "Widget")])
    );
    assert_eq!(symbol_rows(&*s, "wid*", true), rows(&[("a.cs", "widGet")]));
    assert_eq!(
        symbol_rows(&*s, "W*", true),
        rows(&[
            ("z.cs", "WidgetFactory"),
            ("a.cs", "Widget"),
            ("b.cs", "WIDGET")
        ])
    );
    // Non-ASCII letters match exactly; ASCII letters around them still fold.
    let grosse = rows(&[("a.cs", "Gr\u{f6}\u{df}e")]);
    assert_eq!(symbol_rows(&*s, "gr\u{f6}\u{df}e", false), grosse);
    assert_eq!(symbol_rows(&*s, "GR\u{f6}\u{df}E", false), grosse);
    assert!(symbol_rows(&*s, "gr\u{d6}\u{df}e", false).is_empty());
    assert_eq!(symbol_rows(&*s, "gr\u{f6}*", false), grosse);
    assert!(symbol_rows(&*s, "GR\u{d6}*", false).is_empty());
    assert!(symbol_rows(&*s, "gr\u{f6}\u{df}e", true).is_empty());
    // The literal `name\*`, in both modes.
    let ptr = rows(&[("a.cs", "Ptr*")]);
    assert_eq!(symbol_rows(&*s, "ptr\\*", false), ptr);
    assert_eq!(symbol_rows(&*s, "Ptr\\*", false), ptr);
    assert_eq!(symbol_rows(&*s, "Ptr\\*", true), ptr);
    assert!(symbol_rows(&*s, "ptr\\*", true).is_empty());
    // `*` alone is unchanged.
    assert_eq!(symbol_rows(&*s, "*", false), symbol_rows(&*s, "*", true));
    assert_fold_agrees(&*s, "fixture");
}

/// The brute-force answer to `pattern` (ADR 0011 tests): every symbol
/// (`*`, in the store's own order) whose name matches, ASCII-folded on
/// both sides unless `exact_case`.
fn infix_oracle(s: &dyn StoreRead, pattern: &str, exact_case: bool) -> Vec<(String, String)> {
    let parsed = crate::parse_symbol_pattern(pattern).expect("a valid pattern");
    let parsed = if exact_case { parsed } else { parsed.folded() };
    let mut all = SymbolQuery::new("*");
    all.exact_case = true;
    s.search_symbols(&all)
        .unwrap()
        .into_iter()
        .filter(|h| {
            if exact_case {
                parsed.matches(&h.name)
            } else {
                parsed.matches(&h.name.to_ascii_lowercase())
            }
        })
        .map(|h| (h.file, h.name))
        .collect()
}

/// Every infix and suffix answer below equals the brute-force oracle.
fn assert_infix_agrees(s: &dyn Store, what: &str) {
    for p in [
        "*ge*",
        "*GE*",
        "*get*",
        "*Get*",
        "*dget*",
        "*et",
        "*ET",
        "*ab*",
        "*b*c*",
        "*\u{e9}t*",
        "*\u{4e2d}*",
        "*r\\**",
        "*r\\*",
    ] {
        let Ok(parsed) = crate::parse_symbol_pattern(p) else {
            continue;
        };
        assert!(parsed.needs_infix_capability(), "{p}");
        for exact in [false, true] {
            assert_eq!(
                symbol_rows(s, p, exact),
                infix_oracle(s, p, exact),
                "{what}: {p} exact_case={exact}"
            );
        }
    }
}

/// ADR 0011 / story 68 (#278): `*needle*` matches inside a name, `*needle`
/// at its end; folded by default, exact with `exact_case`; same order and
/// paging as a prefix query; every refusal of the D2 table.
fn infix_symbols(h: &Harness) {
    let s = open(h);
    // #278's example.
    ingest_names(&*s, "o", "r", "Gadget.cs", &["Gadget"]);
    let gadget = vec![("Gadget.cs".to_string(), "Gadget".to_string())];
    assert_eq!(symbol_rows(&*s, "*get*", false), gadget);
    assert_eq!(symbol_rows(&*s, "*GET*", false), gadget);
    assert!(symbol_rows(&*s, "*Get*", true).is_empty());
    assert_eq!(symbol_rows(&*s, "*get*", true), gadget);
    assert!(symbol_rows(&*s, "Get", false).is_empty());
    assert!(symbol_rows(&*s, "Get", true).is_empty());
    assert_eq!(symbol_rows(&*s, "*dget", false), gadget);
    assert!(symbol_rows(&*s, "*adg", false).is_empty());
    assert_eq!(symbol_rows(&*s, "*adg*", false), gadget);
    // More names: case variants, escapes, non-ASCII, spread over files in
    // an order that differs from name order.
    ingest_names(&*s, "o", "r", "z.cs", &["ab", "getter", "Ptr*", "*star"]);
    ingest_names(
        &*s,
        "o",
        "r",
        "a.cs",
        &["aB", "Ab", "caf\u{e9}t", "\u{4e2d}\u{6587}"],
    );
    ingest_names(&*s, "n", "r", "m.cs", &["forget", "GetX"]);
    // Order is (org, repo, path, position) whatever the names.
    let rows = |v: &[(&str, &str)]| -> Vec<(String, String)> {
        v.iter()
            .map(|(f, n)| (f.to_string(), n.to_string()))
            .collect()
    };
    assert_eq!(
        symbol_rows(&*s, "*get*", false),
        rows(&[
            ("m.cs", "forget"),
            ("m.cs", "GetX"),
            ("Gadget.cs", "Gadget"),
            ("z.cs", "getter"),
        ])
    );
    // Exact-case ordering: `aB`, `Ab`, `ab` in stream order, the same as
    // the folded prefix query's order; exact case keeps one of them.
    assert_eq!(
        symbol_rows(&*s, "*ab*", false),
        rows(&[("a.cs", "aB"), ("a.cs", "Ab"), ("z.cs", "ab")])
    );
    assert_eq!(
        symbol_rows(&*s, "*ab*", false),
        symbol_rows(&*s, "ab*", false)
    );
    assert_eq!(symbol_rows(&*s, "*Ab*", true), rows(&[("a.cs", "Ab")]));
    // Exact-case filling: exact case drops folded candidates and a limit
    // is still filled by the exact matches that remain.
    let mut q = SymbolQuery::new("*et*");
    q.exact_case = true;
    q.limit = Some(2);
    let page: Vec<_> = s
        .search_symbols(&q)
        .unwrap()
        .into_iter()
        .map(|h| h.name)
        .collect();
    assert_eq!(page, ["forget", "GetX"]);
    // Limits 0 (refused, like every query), 1, N and N+1, and an offset.
    let all = symbol_rows(&*s, "*get*", false);
    let n = all.len();
    let mut q = SymbolQuery::new("*get*");
    q.limit = Some(0);
    assert!(s.search_symbols(&q).is_err() || s.search_symbols(&q).unwrap().is_empty());
    for limit in [1, n, n + 1] {
        q.limit = Some(limit);
        let got: Vec<_> = s
            .search_symbols(&q)
            .unwrap()
            .into_iter()
            .map(|h| (h.file, h.name))
            .collect();
        assert_eq!(got, all[..limit.min(n)].to_vec(), "limit {limit}");
    }
    q.limit = Some(2);
    q.offset = Some(1);
    let got: Vec<_> = s
        .search_symbols(&q)
        .unwrap()
        .into_iter()
        .map(|h| (h.file, h.name))
        .collect();
    assert_eq!(got, all[1..3].to_vec());
    // Prefix equality: every name containing `getter` starts with it.
    assert_eq!(
        symbol_rows(&*s, "*getter*", false),
        symbol_rows(&*s, "getter*", false)
    );
    // Infix is a superset of prefix.
    let infix = symbol_rows(&*s, "*ge*", false);
    for r in symbol_rows(&*s, "ge*", false) {
        assert!(infix.contains(&r), "{r:?}");
    }
    // Escapes: `\*` at either end is a literal star.
    assert_eq!(symbol_rows(&*s, "*tr\\*", false), rows(&[("z.cs", "Ptr*")]));
    assert_eq!(symbol_rows(&*s, "*Ptr\\*", true), rows(&[("z.cs", "Ptr*")]));
    assert!(symbol_rows(&*s, "*ptr\\*", true).is_empty());
    // A needle cannot end in a literal star inside an infix: `*r\**` ends
    // in `**` and is refused as ambiguous, as `foo\**` always was.
    assert!(s.search_symbols(&SymbolQuery::new("*r\\**")).is_err());
    assert_eq!(
        symbol_rows(&*s, "\\*st*", false),
        rows(&[("z.cs", "*star")])
    );
    assert_eq!(
        symbol_rows(&*s, "\\*star", false),
        rows(&[("z.cs", "*star")])
    );
    // Non-ASCII needles (2 and 3 bytes) match exactly.
    assert_eq!(
        symbol_rows(&*s, "*\u{e9}*", false),
        rows(&[("a.cs", "caf\u{e9}t")])
    );
    assert!(symbol_rows(&*s, "*\u{c9}*", false).is_empty());
    assert_eq!(
        symbol_rows(&*s, "*\u{4e2d}*", true),
        rows(&[("a.cs", "\u{4e2d}\u{6587}")])
    );
    // Whitespace is part of the needle.
    assert!(symbol_rows(&*s, "* get *", false).is_empty());
    // Refusals (ADR 0011 D2/D3), in both modes.
    let long = format!("*{}*", "a".repeat(257));
    for (bad, msg) in [
        ("", "empty"),
        ("**", "ambiguous"),
        ("***", "ambiguous"),
        ("**get**", "ambiguous"),
        ("*a*b*", "unescaped"),
        ("*g*", "at least 2 bytes"),
        ("*g", "at least 2 bytes"),
        (long.as_str(), "longer than 256 bytes"),
    ] {
        for exact in [false, true] {
            let mut q = SymbolQuery::new(bad);
            q.exact_case = exact;
            match s.search_symbols(&q) {
                Err(StoreError::Rejected(m)) => assert!(m.contains(msg), "{bad}: {m}"),
                other => panic!("{bad}: expected a refusal, got {other:?}"),
            }
        }
    }
    let ok256 = format!("*{}*", "a".repeat(256));
    assert!(symbol_rows(&*s, &ok256, false).is_empty());
    assert_infix_agrees(&*s, "fixture");
}

/// ADR 0011 tests (cache staleness): infix answers follow every write --
/// ingest, replace, prune, re-index and vacuum -- checked against the
/// brute-force oracle after each.
fn infix_follows_writes(h: &Harness) {
    let s = open(h);
    ingest_names(&*s, "o", "r", "a.cs", &["Gadget", "Widget"]);
    assert_eq!(symbol_rows(&*s, "*dget*", false).len(), 2);
    assert_infix_agrees(&*s, "ingest");
    ingest_names(&*s, "o", "r", "a.cs", &["Sprocket"]);
    assert!(symbol_rows(&*s, "*dget*", false).is_empty());
    assert_eq!(symbol_rows(&*s, "*ROCK*", false).len(), 1);
    assert_infix_agrees(&*s, "replace");
    let (_, ex) = line_symbols(&["Budget"]);
    s.ingest_file_with_origin("o", "r", "c.cs", "casetoy", &ex, Some(ORIGIN_DIRECTORY))
        .unwrap();
    assert_eq!(symbol_rows(&*s, "*dget", false).len(), 1);
    let keep: HashSet<String> = HashSet::new();
    assert_eq!(s.prune_files("o", "r", &keep, false).unwrap(), ["c.cs"]);
    assert!(symbol_rows(&*s, "*dget", false).is_empty());
    assert_infix_agrees(&*s, "prune");
    ingest_names(&*s, "o", "r", "c.cs", &["Budget", "getBudget"]);
    assert_eq!(symbol_rows(&*s, "*dget", false).len(), 2);
    s.vacuum().unwrap();
    assert_eq!(symbol_rows(&*s, "*dget", false).len(), 2);
    assert_infix_agrees(&*s, "vacuum");
}

/// ADR 0010 D4: `sym_fold` stays in step with `sym_idx` through re-index,
/// replace, prune and vacuum, checked by query results.
fn sym_fold_follows_writes(h: &Harness) {
    let s = open(h);
    ingest_names(&*s, "o", "r", "a.cs", &["Widget", "Gadget"]);
    ingest_names(&*s, "o", "r", "b.cs", &["widget"]);
    assert_eq!(symbol_rows(&*s, "WIDGET", false).len(), 2);
    assert_fold_agrees(&*s, "ingest");
    // Re-index unchanged: nothing moves.
    ingest_names(&*s, "o", "r", "a.cs", &["Widget", "Gadget"]);
    assert_eq!(symbol_rows(&*s, "WIDGET", false).len(), 2);
    // Replace: the old names go, the new ones come.
    ingest_names(&*s, "o", "r", "a.cs", &["Sprocket"]);
    assert_eq!(
        symbol_rows(&*s, "widget", false),
        [("b.cs".to_string(), "widget".to_string())]
    );
    assert!(symbol_rows(&*s, "gadget", false).is_empty());
    assert_eq!(symbol_rows(&*s, "SPROCKET", false).len(), 1);
    assert_fold_agrees(&*s, "replace");
    // Prune: c.cs (a directory origin) leaves; agent-supplied files stay.
    let (_, ex) = line_symbols(&["Gizmo"]);
    s.ingest_file_with_origin("o", "r", "c.cs", "casetoy", &ex, Some(ORIGIN_DIRECTORY))
        .unwrap();
    let keep: HashSet<String> = HashSet::new();
    assert_eq!(s.prune_files("o", "r", &keep, false).unwrap(), ["c.cs"]);
    assert!(symbol_rows(&*s, "gizmo", false).is_empty());
    assert_fold_agrees(&*s, "prune");
    s.vacuum().unwrap();
    assert_eq!(symbol_rows(&*s, "sprocket", false).len(), 1);
    assert_fold_agrees(&*s, "vacuum");
}

/// Epic story 61: the per-file sort key `search` filters and sorts on stays
/// in step with the File rows through ingest, re-index with a new
/// language, prune and vacuum, checked by query results (order, language,
/// org and repo filters).
fn file_keys_follow_writes(h: &Harness) {
    let s = open(h);
    type Row = (String, Option<String>, Option<String>, Option<String>);
    let files = |q: &Query| -> Vec<Row> {
        s.search(q)
            .unwrap()
            .into_iter()
            .map(|h| (h.org, h.repo, h.file, h.language))
            .collect()
    };
    let row = |o: &str, r: &str, f: &str, l: &str| -> Row {
        (
            o.to_string(),
            Some(r.to_string()),
            Some(f.to_string()),
            Some(l.to_string()),
        )
    };
    s.ingest_file("o2", "r", "b.zig", "zig", &plain("hot x"))
        .unwrap();
    s.ingest_file("o1", "r2", "a.zig", "ZIG", &plain("hot y"))
        .unwrap();
    s.ingest_file("o1", "r1", "z/c.zig", "zig", &plain("hot z"))
        .unwrap();
    let mut q = Query::new("hot");
    q.grain = Grain::File;
    assert_eq!(
        files(&q),
        [
            row("o1", "r1", "z/c.zig", "zig"),
            row("o1", "r2", "a.zig", "zig"),
            row("o2", "r", "b.zig", "zig"),
        ]
    );
    // Re-index with another language: the language filter follows.
    s.ingest_file("o1", "r2", "a.zig", "odin", &plain("hot y"))
        .unwrap();
    q.language = Some("ODIN".into());
    assert_eq!(files(&q), [row("o1", "r2", "a.zig", "odin")]);
    q.language = Some("zig".into());
    q.org = Some("o1".into());
    assert_eq!(files(&q), [row("o1", "r1", "z/c.zig", "zig")]);
    // Prune: a directory-origin file leaves the candidates.
    s.ingest_file_with_origin(
        "o2",
        "r",
        "a.zig",
        "zig",
        &plain("hot"),
        Some(ORIGIN_DIRECTORY),
    )
    .unwrap();
    q.org = Some("o2".into());
    q.repo = Some("r".into());
    assert_eq!(
        files(&q),
        [
            row("o2", "r", "a.zig", "zig"),
            row("o2", "r", "b.zig", "zig")
        ]
    );
    let keep: HashSet<String> = HashSet::new();
    assert_eq!(s.prune_files("o2", "r", &keep, false).unwrap(), ["a.zig"]);
    assert_eq!(files(&q), [row("o2", "r", "b.zig", "zig")]);
    s.vacuum().unwrap();
    let mut all = Query::new("hot");
    all.grain = Grain::File;
    assert_eq!(
        files(&all),
        [
            row("o1", "r1", "z/c.zig", "zig"),
            row("o1", "r2", "a.zig", "odin"),
            row("o2", "r", "b.zig", "zig"),
        ]
    );
}

/// Epic story 61: with many more candidate files than the lazy sort's first
/// chunk (64), across orgs, repos and directories ingested out of order, an
/// unlimited or large-limit search returns every file in full (org, repo,
/// path) order, as do pages that cross chunk boundaries.
fn many_candidates_keep_full_order(h: &Harness) {
    let s = open(h);
    let mut want: Vec<(String, String, String)> = Vec::new();
    // 210 files, in a scrambled ingest order (i * 97 mod 210).
    for k in 0..210u32 {
        let i = (k * 97) % 210;
        let org = ["ob", "oa"][(i % 2) as usize];
        let repo = ["r3", "r1", "r2"][(i % 3) as usize];
        let path = format!("d{}/f{:03}.zig", i % 5, (i * 37) % 211);
        s.ingest_file(org, repo, &path, "zig", &plain("hot"))
            .unwrap();
        want.push((org.into(), repo.into(), path));
    }
    want.sort();
    let got = |q: &Query| -> Vec<(String, String, String)> {
        s.search(q)
            .unwrap()
            .into_iter()
            .map(|h| (h.org, h.repo.unwrap(), h.file.unwrap()))
            .collect()
    };
    for grain in [Grain::Token, Grain::File] {
        let mut q = Query::new("hot");
        q.grain = grain;
        assert_eq!(got(&q), want, "{grain:?}, no limit");
        q.limit = Some(1000);
        assert_eq!(got(&q), want, "{grain:?}, limit 1000");
        for (off, lim) in [(0, 65), (60, 10), (63, 2), (100, 100), (190, 50)] {
            q.offset = Some(off);
            q.limit = Some(lim);
            let end = (off + lim).min(want.len());
            assert_eq!(
                got(&q),
                want[off..end],
                "{grain:?} offset {off} limit {lim}"
            );
        }
    }
}

/// The folded lookup agrees with a brute-force fold-and-filter over every
/// symbol (ADR 0010 D4), for exact and prefix patterns, in both modes, and in
/// the same order.
pub(crate) fn assert_fold_agrees(s: &dyn StoreRead, what: &str) {
    let fold = |t: &str| t.to_ascii_lowercase();
    let mut all_q = SymbolQuery::new("*");
    all_q.exact_case = true;
    let all = s.search_symbols(&all_q).unwrap();
    let key = |h: &crate::SymbolHit| (h.org.clone(), h.repo.clone(), h.file.clone(), h.span);
    let mut names: Vec<&str> = all.iter().map(|h| h.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        if name.is_empty() || name.contains('*') || name.ends_with('\\') {
            continue;
        }
        let filter = |pred: &dyn Fn(&str) -> bool| -> Vec<_> {
            all.iter().filter(|h| pred(&h.name)).map(key).collect()
        };
        let run = |pattern: &str, exact_case: bool| -> Vec<_> {
            let mut q = SymbolQuery::new(pattern);
            q.exact_case = exact_case;
            s.search_symbols(&q).unwrap().iter().map(key).collect()
        };
        let folded = fold(name);
        let want = filter(&|n| fold(n) == folded);
        assert_eq!(run(name, false), want, "{what}: `{name}`");
        assert_eq!(
            run(&name.to_ascii_uppercase(), false),
            want,
            "{what}: upper `{name}`"
        );
        assert_eq!(
            run(name, true),
            filter(&|n| n == name),
            "{what}: exact `{name}`"
        );
        let cut = name.char_indices().nth(2).map_or(name.len(), |(i, _)| i);
        let prefix = &name[..cut];
        let pf = fold(prefix);
        assert_eq!(
            run(&format!("{}*", prefix.to_ascii_uppercase()), false),
            filter(&|n| fold(n).starts_with(&pf)),
            "{what}: prefix `{prefix}*`"
        );
        assert_eq!(
            run(&format!("{prefix}*"), true),
            filter(&|n| n.starts_with(prefix)),
            "{what}: exact prefix `{prefix}*`"
        );
    }
}
