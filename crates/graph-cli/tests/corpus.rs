//! Checks over the vendored public test corpus (testdata/corpus): the manifest
//! is consistent and public-only, cross-repo links resolve, and every token of
//! every file is parsed with exact spans and stored in the graph.
use graph_core::tokenizer::tokenize;
use graph_core::{detect_language_from_content, TokenClass};
use graph_store::{BatchFile, Query, Store, StoreRead, V2Store};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus")
}

/// A registry with every extractor the CLI ships.
fn shipped_registry() -> graph_core::Registry {
    let mut r = graph_core::Registry::default();
    for e in graph_cli::shipped_extractors() {
        r.register(e);
    }
    r
}

fn manifest() -> Value {
    serde_json::from_str(&std::fs::read_to_string(corpus_dir().join("corpus.json")).unwrap())
        .unwrap()
}

fn strings(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect()
}

/// Every file under `dir`, relative and sorted, `/`-separated.
fn files(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                out.push(
                    p.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn manifest_is_consistent_public_and_licensed() {
    let m = manifest();
    let repos = m["repos"].as_array().unwrap();
    let dirs: BTreeSet<&str> = repos.iter().map(|r| r["dir"].as_str().unwrap()).collect();
    assert_eq!(dirs.len(), repos.len(), "duplicate repo dirs");
    // Every folder on disk is a declared repo, and vice versa.
    let root: Vec<_> = std::fs::read_dir(corpus_dir())
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    assert!(
        root.iter()
            .all(|e| e.path().is_dir() || e.file_name() == "corpus.json"),
        "stray file in corpus root"
    );
    let on_disk: BTreeSet<String> = root
        .into_iter()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        on_disk,
        dirs.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>()
    );
    // Every repo belongs to exactly one application; each app has several or a single repo.
    let mut owner: BTreeMap<&str, &str> = BTreeMap::new();
    for app in m["applications"].as_array().unwrap() {
        for r in strings(&app["repos"]) {
            assert!(dirs.contains(r), "app references unknown repo {r}");
            assert!(
                owner.insert(r, app["name"].as_str().unwrap()).is_none(),
                "{r} in two apps"
            );
        }
    }
    assert_eq!(owner.len(), dirs.len(), "repo without an application");
    for r in repos {
        let dir = corpus_dir().join(r["dir"].as_str().unwrap());
        let upstream = r["upstream"].as_str().unwrap();
        // Public GitHub code only, never the maintainer's own (possibly private) repos.
        assert!(upstream.starts_with("https://github.com/"), "{upstream}");
        let slug = upstream
            .trim_start_matches("https://github.com/")
            .trim_end_matches('/')
            .trim_end_matches(".git");
        assert_eq!(slug.split('/').count(), 2, "{upstream}");
        let owner_name = slug.split('/').next().unwrap().to_lowercase();
        for banned in ["p47phoenix", "michaelconne"] {
            assert_ne!(
                owner_name, banned,
                "corpus must not contain personal repos: {upstream}"
            );
        }
        let license = r["license"].as_str().unwrap();
        assert!(
            license == "MIT" || license == "Apache-2.0" || license == "MIT OR Apache-2.0",
            "{license}"
        );
        assert_eq!(r["commit"].as_str().unwrap().len(), 40);
        let listing = files(&dir);
        let texts: Vec<String> = listing
            .iter()
            .filter(|f| f.starts_with("LICENSE"))
            .map(|f| std::fs::read_to_string(dir.join(f)).unwrap())
            .collect();
        assert!(!texts.is_empty(), "{dir:?} has no license file");
        let mit = texts
            .iter()
            .any(|t| t.contains("Permission is hereby granted"));
        let apache = texts.iter().any(|t| t.contains("Apache License"));
        match license {
            "MIT" => assert!(mit, "{dir:?}: MIT text missing"),
            "Apache-2.0" => assert!(apache, "{dir:?}: Apache text missing"),
            _ => assert!(mit || apache, "{dir:?}: no recognisable licence text"),
        }
        let up = std::fs::read_to_string(dir.join("UPSTREAM.md")).unwrap();
        assert!(up.contains(upstream) && up.contains(r["commit"].as_str().unwrap()));
    }
}

#[test]
fn cross_repo_links_resolve() {
    let m = manifest();
    let dirs: BTreeSet<&str> = m["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["dir"].as_str().unwrap())
        .collect();
    let mut owner: BTreeMap<&str, &str> = BTreeMap::new();
    for app in m["applications"].as_array().unwrap() {
        for r in strings(&app["repos"]) {
            owner.insert(r, app["name"].as_str().unwrap());
        }
    }
    let links = m["links"].as_array().unwrap();
    assert!(links.len() >= 6);
    for l in links {
        let (from, to) = (l["from"].as_str().unwrap(), l["to"].as_str().unwrap());
        assert!(
            dirs.contains(from) && dirs.contains(to) && from != to,
            "{l}"
        );
        assert_eq!(
            owner[from], owner[to],
            "links stay inside one application: {l}"
        );
        for side in ["from", "to"] {
            let repo = l[side].as_str().unwrap();
            let file = l[format!("{side}_file")].as_str().unwrap();
            let needle = l[format!("{side}_contains")].as_str().unwrap();
            let text = std::fs::read_to_string(corpus_dir().join(repo).join(file))
                .unwrap_or_else(|e| panic!("{repo}/{file}: {e}"));
            assert!(
                text.contains(needle),
                "{repo}/{file} does not contain {needle:?}"
            );
        }
    }
    // Every multi-repo application is connected by links.
    for app in m["applications"].as_array().unwrap() {
        let repos = strings(&app["repos"]);
        if repos.len() < 2 {
            continue;
        }
        let mut reached: BTreeSet<&str> = BTreeSet::from([repos[0]]);
        loop {
            let before = reached.len();
            for l in links {
                let (a, b) = (l["from"].as_str().unwrap(), l["to"].as_str().unwrap());
                if reached.contains(a) || reached.contains(b) {
                    reached.insert(a);
                    reached.insert(b);
                }
            }
            if reached.len() == before {
                break;
            }
        }
        for r in &repos {
            assert!(
                reached.contains(r),
                "{r} is not linked to the rest of {}",
                app["name"]
            );
        }
    }
}

/// Parse checks for every text file: tokens are exact, in order, non-overlapping,
/// and account for every non-whitespace byte.
#[test]
fn every_token_is_parsed_exactly() {
    let m = manifest();
    let (mut n_files, mut n_tokens) = (0usize, 0usize);
    for r in m["repos"].as_array().unwrap() {
        let name = r["dir"].as_str().unwrap();
        let dir = corpus_dir().join(name);
        let mut langs: BTreeSet<String> = BTreeSet::new();
        let mut repo_tokens = 0usize;
        let registry = shipped_registry();
        for rel in files(&dir) {
            let bytes = std::fs::read(dir.join(&rel)).unwrap();
            let src =
                String::from_utf8(bytes).unwrap_or_else(|_| panic!("{name}/{rel} is not UTF-8"));
            langs.insert(registry.detect_language(&rel, &src));
            let toks = tokenize(&src);
            let mut covered = 0usize;
            let mut prev_end = 0usize;
            for t in &toks {
                let (s, e) = (t.span.start as usize, t.span.end as usize);
                assert!(
                    s >= prev_end && e > s,
                    "{name}/{rel}: bad order at byte {s}"
                );
                assert_eq!(
                    &src[s..e],
                    t.text,
                    "{name}/{rel}: text mismatch at byte {s}"
                );
                assert!(
                    src[prev_end..s]
                        .chars()
                        .all(|c| c.is_whitespace() || c == '\u{feff}'),
                    "{name}/{rel}: unparsed bytes before {s}"
                );
                covered += e - s;
                prev_end = e;
            }
            assert!(
                src[prev_end..]
                    .chars()
                    .all(|c| c.is_whitespace() || c == '\u{feff}'),
                "{name}/{rel}: unparsed tail"
            );
            assert!(covered <= src.len());
            repo_tokens += toks.len();
            assert!(
                !toks.iter().any(|t| t.class == TokenClass::Other),
                "{name}/{rel}: unexpected class"
            );
            n_files += 1;
            n_tokens += toks.len();
        }
        assert!(repo_tokens > 200, "{name}: only {repo_tokens} tokens");
        for want in strings(&r["languages"]) {
            assert!(
                langs.contains(want),
                "{name}: expected language {want}, detected {langs:?}"
            );
        }
    }
    assert!(
        n_files > 400 && n_tokens > 100_000,
        "{n_files} files, {n_tokens} tokens"
    );
}

/// Index the whole corpus (one org per application, one repo per folder) and
/// check the graph holds exactly the tokens the parser produced.
#[test]
fn every_parsed_token_is_stored() {
    let m = manifest();
    let db = tempfile::tempdir().unwrap();
    let mut store = V2Store::open(db.path().join("corpus.redb")).unwrap();
    for e in graph_cli::shipped_extractors() {
        store.register(e);
    }
    // The store owns its extractors, so build a second set to compute the
    // expected tokens independently.
    let registry = shipped_registry();
    let mut expected: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut expected_by_lang: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    let mut rust_symbols = 0;
    for app in m["applications"].as_array().unwrap() {
        let org = app["name"].as_str().unwrap();
        for repo in strings(&app["repos"]) {
            let dir = corpus_dir().join(repo);
            // One write transaction per repo instead of one per file.
            let rels = files(&dir);
            let contents: Vec<Vec<u8>> = rels
                .iter()
                .map(|rel| std::fs::read(dir.join(rel)).unwrap())
                .collect();
            let batch: Vec<BatchFile> = rels
                .iter()
                .zip(&contents)
                .map(|(rel, bytes)| BatchFile {
                    path: rel,
                    bytes,
                    language: None,
                    origin: None,
                    ..Default::default()
                })
                .collect();
            let stats = store
                .index_batch(org, repo, &batch, graph_store::IndexOptions::default())
                .unwrap();
            for ((rel, bytes), st) in rels.iter().zip(&contents).zip(stats) {
                let st = st.unwrap();
                let src = std::str::from_utf8(bytes).unwrap();
                let lang = registry.detect_language(rel, src);
                assert!(
                    !st.has_errors || lang == "rust",
                    "{repo}/{rel} unexpectedly flagged has_errors"
                );
                if lang == "rust" {
                    rust_symbols += st.symbols;
                }
                // Stored tokens are identical to the registered extractor's
                // (or the fallback tokenizer's), in text, class and span.
                let stored = store.file_tokens(org, repo, rel).unwrap().unwrap();
                let parsed = registry.extract(&lang, src).tokens;
                assert_eq!(stored.len(), parsed.len(), "{repo}/{rel}");
                for (a, b) in stored.iter().zip(&parsed) {
                    assert_eq!(
                        (&a.name, a.token_class, a.span),
                        (&b.text, Some(b.class), Some(b.span)),
                        "{repo}/{rel}"
                    );
                }
                *expected.entry((org.into(), repo.into())).or_default() += parsed.len();
                *expected_by_lang
                    .entry((org.into(), repo.into(), lang))
                    .or_default() += parsed.len();
            }
        }
    }
    // Totals per repo and per language agree with what `describe` reports.
    for info in store.describe(None, None).unwrap() {
        let total: usize = info.languages.values().map(|l| l.tokens).sum();
        assert_eq!(
            total,
            expected[&(info.org.clone(), info.repo.clone())],
            "{}/{}",
            info.org,
            info.repo
        );
        for (lang, li) in &info.languages {
            assert_eq!(
                li.tokens,
                expected_by_lang[&(info.org.clone(), info.repo.clone(), lang.clone())]
            );
        }
    }
    assert!(
        rust_symbols > 50,
        "Rust extractor found only {rust_symbols} symbols in anyhow"
    );
    // The C# scanner finds real declarations with exact spans.
    let mut q = graph_store::SymbolQuery::new("AbstractRebusTransport");
    q.language = Some("csharp".into());
    let hits = store.search_symbols(&q).unwrap();
    let class = hits
        .iter()
        .find(|h| h.lang_kind.as_deref() == Some("class"))
        .expect("AbstractRebusTransport class");
    assert_eq!(class.file, "Rebus/Transport/AbstractRebusTransport.cs");
    let mut q = graph_store::SymbolQuery::new("*");
    q.language = Some("csharp".into());
    q.kind = Some("method".into());
    let methods = store.search_symbols(&q).unwrap();
    assert!(
        methods.iter().any(|h| h
            .qualified
            .starts_with("Rebus.Transport::AbstractRebusTransport::")),
        "no methods nested in AbstractRebusTransport"
    );
    // #269: enum members are constants nested in their enum.
    let mut q = graph_store::SymbolQuery::new("*");
    q.language = Some("csharp".into());
    q.kind = Some("constant".into());
    let mut members: Vec<_> = store
        .search_symbols(&q)
        .unwrap()
        .into_iter()
        .filter(|h| h.file == "Rebus/Logging/LogLevel.cs")
        .map(|h| {
            assert_eq!(h.lang_kind.as_deref(), Some("enum_member"));
            (h.span.map(|s| s.start_line), h.qualified)
        })
        .collect();
    members.sort();
    let members: Vec<_> = members.into_iter().map(|m| m.1).collect();
    assert_eq!(
        members,
        [
            "Rebus.Logging::LogLevel::Debug",
            "Rebus.Logging::LogLevel::Info",
            "Rebus.Logging::LogLevel::Warn",
            "Rebus.Logging::LogLevel::Error"
        ]
    );
    // #269: Java enum constants, TypeScript enum members, C/C++
    // enumerators and Rust enum variants likewise.
    for (lang, lang_kind, file, want) in [
        (
            "java",
            "enum_constant",
            "src/main/java/io/spring/application/CursorPager.java",
            &[
                "io.spring.application::CursorPager::Direction::PREV",
                "io.spring.application::CursorPager::Direction::NEXT",
            ][..],
        ),
        (
            "typescript",
            "enum_member",
            "src/app/core/models/loading-state.model.ts",
            &[
                "LoadingState::NOT_LOADED",
                "LoadingState::LOADING",
                "LoadingState::LOADED",
            ][..],
        ),
        (
            "c",
            "enumerator",
            "cJSON_Utils.c",
            &[
                "patch_operation::INVALID",
                "patch_operation::ADD",
                "patch_operation::REMOVE",
                "patch_operation::REPLACE",
                "patch_operation::MOVE",
                "patch_operation::COPY",
                "patch_operation::TEST",
            ][..],
        ),
        (
            "cpp",
            "enumerator",
            "include/cxxopts.hpp",
            &[
                "cxxopts::ImplicitArgPolicy::Disabled",
                "cxxopts::ImplicitArgPolicy::Enabled",
                "cxxopts::PositionalMode::Replace",
                "cxxopts::PositionalMode::Append",
            ][..],
        ),
        (
            "rust",
            "variant",
            "src/chain.rs",
            &["ChainState::Linked", "ChainState::Buffered"][..],
        ),
    ] {
        let mut q = graph_store::SymbolQuery::new("*");
        q.language = Some(lang.into());
        q.kind = Some("constant".into());
        let mut members: Vec<_> = store
            .search_symbols(&q)
            .unwrap()
            .into_iter()
            // cxxopts also has `const` constants.
            .filter(|h| h.file == file && h.lang_kind.as_deref() != Some("const"))
            .map(|h| {
                assert_eq!(h.lang_kind.as_deref(), Some(lang_kind));
                (h.span.map(|s| s.start), h.qualified)
            })
            .collect();
        members.sort();
        let members: Vec<_> = members.into_iter().map(|m| m.1).collect();
        assert_eq!(members, want, "{file}");
    }
    let cs_symbols: usize = store
        .describe(None, None)
        .unwrap()
        .iter()
        .filter_map(|i| i.languages.get("csharp"))
        .map(|l| l.symbols)
        .sum();
    assert!(
        cs_symbols > 500,
        "C# extractor found only {cs_symbols} symbols"
    );
    // ASP.NET markup: server controls and directives on a real site.
    let mut q = graph_store::SymbolQuery::new("containerPlaceHolder");
    q.language = Some("aspx".into());
    let hits = store.search_symbols(&q).unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].lang_kind.as_deref(), Some("control"));
    assert_eq!(hits[0].file, "web/UserControls/PersonControl.ascx");
    let mut q = graph_store::SymbolQuery::new("*");
    q.language = Some("aspx".into());
    q.repo = Some("webforms".into());
    let aspx = store.search_symbols(&q).unwrap();
    let kinds: BTreeSet<_> = aspx.iter().filter_map(|h| h.lang_kind.clone()).collect();
    for k in ["directive", "control", "binding", "server_script"] {
        assert!(kinds.contains(k), "no aspx {k} symbol: {kinds:?}");
    }
    // Server-side C# in `<script runat="server">` (#72): default.aspx says
    // `Language="C#"`, so its method nests in the server_script module.
    // ViewPeople.aspx names no language (the site sets it in web.config,
    // which a per-file extractor cannot see; Web Forms' default is VB), so
    // its script stays markup.
    let in_file = |file: &str, name: &str, kind: &str| {
        aspx.iter()
            .find(|h| h.name == name && h.lang_kind.as_deref() == Some(kind) && h.file == file)
    };
    assert!(in_file("web/ViewPeople.aspx", "server_script", "server_script").is_none());
    let in_view = |name: &str, kind: &str| {
        in_file("web/default.aspx", name, kind)
            .unwrap_or_else(|| panic!("no {kind} {name} in default.aspx"))
    };
    let module = in_view("server_script", "server_script").span.unwrap();
    let h = in_view("Page_Init", "method").span.unwrap();
    assert!(
        module.start <= h.start && h.end <= module.end,
        "Page_Init {h:?} not inside {module:?}"
    );
    // Java: classes nest in their package, methods in their class.
    let mut q = graph_store::SymbolQuery::new("ArticleApi");
    q.language = Some("java".into());
    let hits = store.search_symbols(&q).unwrap();
    let class = hits
        .iter()
        .find(|h| h.lang_kind.as_deref() == Some("class"))
        .expect("ArticleApi class");
    assert_eq!(class.file, "src/main/java/io/spring/api/ArticleApi.java");
    let mut q = graph_store::SymbolQuery::new("*");
    q.language = Some("java".into());
    q.kind = Some("method".into());
    let methods = store.search_symbols(&q).unwrap();
    assert!(
        methods
            .iter()
            .any(|h| h.qualified.starts_with("io.spring.api::ArticleApi::")),
        "no methods nested in io.spring.api::ArticleApi"
    );
    // TypeScript: Angular services, their methods, and interfaces.
    let mut q = graph_store::SymbolQuery::new("ArticlesService");
    q.language = Some("typescript".into());
    let hits = store.search_symbols(&q).unwrap();
    let class = hits
        .iter()
        .find(|h| h.lang_kind.as_deref() == Some("class"))
        .expect("ArticlesService class");
    assert_eq!(
        class.file,
        "src/app/features/article/services/articles.service.ts"
    );
    let mut q = graph_store::SymbolQuery::new("*");
    q.language = Some("typescript".into());
    q.kind = Some("method".into());
    let methods = store.search_symbols(&q).unwrap();
    for m in ["ArticlesService::query", "ArticlesService::get"] {
        assert!(
            methods.iter().any(|h| h.qualified == m),
            "no TypeScript method {m}"
        );
    }
    let mut q = graph_store::SymbolQuery::new("User");
    q.language = Some("typescript".into());
    let hits = store.search_symbols(&q).unwrap();
    assert!(
        hits.iter()
            .any(|h| h.lang_kind.as_deref() == Some("interface")
                && h.file == "src/app/core/auth/user.model.ts"),
        "{hits:?}"
    );
    // Python: methods nest in their class, functions and constants at module
    // level.
    let mut q = graph_store::SymbolQuery::new("*");
    q.language = Some("python".into());
    q.repo = Some("requests".into());
    let py = store.search_symbols(&q).unwrap();
    let has = |qualified: &str, kind: &str, file: &str| {
        py.iter().any(|h| {
            h.qualified == qualified && h.lang_kind.as_deref() == Some(kind) && h.file == file
        })
    };
    for (qualified, kind, file) in [
        ("CaseInsensitiveDict", "class", "src/requests/structures.py"),
        (
            "CaseInsensitiveDict::__init__",
            "method",
            "src/requests/structures.py",
        ),
        ("request", "function", "src/requests/api.py"),
        ("HOOKS", "constant", "src/requests/hooks.py"),
    ] {
        assert!(
            has(qualified, kind, file),
            "no Python {kind} {qualified} in {file}"
        );
    }
    // C, C++, Go and Scala scanners on real code: exact files and kinds,
    // and nesting (methods under their class, members under the package).
    let one = |name: &str, lang: &str, kind: &str| {
        let mut q = graph_store::SymbolQuery::new(name);
        q.language = Some(lang.into());
        let hits = store.search_symbols(&q).unwrap();
        hits.into_iter()
            .find(|h| h.lang_kind.as_deref() == Some(kind))
            .unwrap_or_else(|| panic!("no {lang} {kind} {name}"))
    };
    assert_eq!(one("cJSON_Parse", "c", "function").file, "cJSON.c");
    assert_eq!(one("cJSON", "c", "struct").file, "cJSON.h");
    assert_eq!(one("CJSON_VERSION_MAJOR", "c", "macro").file, "cJSON.h");
    assert_eq!(one("cJSON_bool", "c", "typedef").file, "cJSON.h");
    let opts = one("Options", "cpp", "class");
    assert_eq!(opts.file, "include/cxxopts.hpp");
    assert!(one("parse_positional", "cpp", "method")
        .qualified
        .contains("Options::parse_positional"));
    one("cxxopts", "cpp", "namespace");
    let m = one("Fprint", "go", "method");
    assert_eq!(m.file, "color.go");
    assert!(m.qualified.starts_with("color::"), "{}", m.qualified);
    one("Color", "go", "struct");
    one("FgRed", "go", "const");
    one("Str", "scala", "class");
    one("ErrorMode", "scala", "trait");
    one("Throw", "scala", "case object");
    assert!(one("overlay", "scala", "def")
        .qualified
        .contains("Str::overlay"));
    for lang in ["c", "cpp", "go", "scala"] {
        let n: usize = store
            .describe(None, None)
            .unwrap()
            .iter()
            .filter_map(|i| i.languages.get(lang))
            .map(|l| l.symbols)
            .sum();
        assert!(n > 100, "{lang} extractor found only {n} symbols");
    }
    // F#, Haskell, Elixir and GDScript: one declaration each, with its kind
    // and nesting, on real code.
    for (lang, name, lang_kind, qualified) in [
        (
            "fsharp",
            "IArgParserTemplate",
            "interface",
            "Argu::IArgParserTemplate",
        ),
        (
            "haskell",
            "rangeParse",
            "function",
            "PostgREST.RangeQuery::rangeParse",
        ),
        (
            "elixir",
            "NimbleOptions.Docs",
            "defmodule",
            "NimbleOptions.Docs",
        ),
        ("gdscript", "destroy", "func", "Enemy::destroy"),
    ] {
        let mut q = graph_store::SymbolQuery::new(name);
        q.language = Some(lang.into());
        let hits = store.search_symbols(&q).unwrap();
        assert!(
            hits.iter()
                .any(|h| h.lang_kind.as_deref() == Some(lang_kind) && h.qualified == qualified),
            "{lang} {name}: {hits:?}"
        );
    }
    // Elixir functions nest in their module (a Type, for the class grain).
    let mut q = graph_store::SymbolQuery::new("*");
    q.language = Some("elixir".into());
    q.kind = Some("method".into());
    let methods = store.search_symbols(&q).unwrap();
    assert!(
        methods.len() > 50
            && methods
                .iter()
                .all(|h| h.qualified.starts_with("NimbleOptions")),
        "{} Elixir methods",
        methods.len()
    );
    // COBOL, RPG and assembly: real programs yield their symbols.
    let spot = |name: &str, lang: &str, lang_kind: &str, file: &str| {
        let mut q = graph_store::SymbolQuery::new(name);
        q.language = Some(lang.into());
        let hits = store.search_symbols(&q).unwrap();
        assert!(
            hits.iter()
                .any(|h| h.lang_kind.as_deref() == Some(lang_kind) && h.file == file),
            "{lang} {lang_kind} {name} not found in {file}: {hits:?}"
        );
    };
    spot("cow", "cobol", "program", "cow.cbl");
    spot("web-header", "cobol", "paragraph", "cow.cbl");
    spot("start-readfile", "cobol", "paragraph", "cowtemplate.cbl");
    spot(
        "the-values",
        "cobol",
        "level-01",
        "controllers/showname.cbl",
    );
    spot(
        "working-storage",
        "cobol",
        "section",
        "controllers/showsum.cbl",
    );
    spot(
        "convertObjectToValues",
        "rpg",
        "procedure",
        "examples/JSONPARS5B.JSON-Build-from-scratch-different-ways.rpgle",
    );
    spot(
        "stockList",
        "rpg",
        "ds",
        "examples/JSONPARS5B.JSON-Build-from-scratch-different-ways.rpgle",
    );
    spot(
        "myTrace",
        "rpg",
        "interface",
        "examples/JSONPARS0A.JSON-Basic-features.rpgle",
    );
    spot("start", "asm", "label", "snake.asm");
    spot("SUMFN", "asm", "label", "Chapter 06/codesnippets.s");
    spot("PUSH2", "asm", "macro", "Chapter 06/codesnippets.s");
    spot("VAR1", "asm", "equ", "Chapter 06/codesnippets.s");
    spot("hexstr", "asm", "data", "Chapter 04/printdword.s");
    // MASM (PROC/ENDP, STRUCT, MACRO), ARM32 GNU as and AT&T x86 GNU as.
    spot("DrawWall", "asm", "proc", "main.asm/main.asm/main.asm");
    spot("Arena", "asm", "struct", "source/main.asm");
    spot("macrowhile", "asm", "macro", "source/chapters/macros.asm");
    spot("_prompt", "asm", "label", "game1/prompt.asm");
    spot("swtch", "asm", "label", "swtch.S");
    // Fixed-form and mixed RPG IV: a P spec with a `...` long name, a D-spec
    // data structure inside it, and a C-spec subroutine.
    spot(
        "list_sort_insertionSort",
        "rpg",
        "procedure",
        "main/linkedlist/llist_sort.rpgle",
    );
    spot("header", "rpg", "ds", "main/linkedlist/llist_sort.rpgle");
    spot(
        "httpCodes",
        "rpg",
        "standalone",
        "code_examples/rpg/COMPTIMARR.rpgle",
    );
    spot(
        "GetConfig",
        "rpg",
        "subroutine",
        "tests/rpgle/CBKPCFGREA.rpgle",
    );
    // IBM-style COBOL: sequence numbers in columns 1-6, an identification
    // area in 73-80, and copybooks.
    spot("CBACT01C", "cobol", "program", "app/cbl/CBACT01C.cbl");
    spot("CC-WORK-AREAS", "cobol", "level-01", "app/cpy/CVCRD01Y.cpy");
    let span_of = |name: &str, lang: &str, lang_kind: &str| {
        let mut q = graph_store::SymbolQuery::new(name);
        q.language = Some(lang.into());
        store
            .search_symbols(&q)
            .unwrap()
            .into_iter()
            .find(|h| h.lang_kind.as_deref() == Some(lang_kind))
            .and_then(|h| h.span)
            .unwrap_or_else(|| panic!("no span for {lang} {name}"))
    };
    // The level-01 item starts after the sequence number (columns 1-6) and
    // the indicator column, not in them.
    let s = span_of("CC-WORK-AREAS", "cobol", "level-01");
    assert_eq!((s.start_line, s.start_col), (1, 8), "{s:?}");
    let cpy =
        std::fs::read_to_string(corpus_dir().join("carddemo-cobol/app/cpy/CVCRD01Y.cpy")).unwrap();
    assert!(cpy[s.start as usize..].starts_with("01  CC-WORK-AREAS"));
    // In COBTUPDT every line carries an identification area in 73-80; the
    // program symbol still starts at column 8 of its PROGRAM-ID line.
    let s = span_of("COBTUPDT", "cobol", "program");
    assert_eq!((s.start_line, s.start_col), (22, 8), "{s:?}");
    // A paragraph name may start with a digit (#196).
    spot(
        "1000-ACCTFILE-GET-NEXT",
        "cobol",
        "paragraph",
        "app/cbl/CBACT01C.cbl",
    );
    let mut q = graph_store::SymbolQuery::new("1000-ACCTFILE-GET-NEXT");
    q.language = Some("cobol".into());
    let s = store
        .search_symbols(&q)
        .unwrap()
        .into_iter()
        .find(|h| h.file == "app/cbl/CBACT01C.cbl")
        .and_then(|h| h.span)
        .expect("1000-ACCTFILE-GET-NEXT has a span in CBACT01C.cbl");
    assert_eq!((s.start_line, s.start_col), (165, 8), "{s:?}");
    let cbl =
        std::fs::read_to_string(corpus_dir().join("carddemo-cobol/app/cbl/CBACT01C.cbl")).unwrap();
    assert!(cbl[s.start as usize..].starts_with("1000-ACCTFILE-GET-NEXT."));
    // A fixed-form P spec runs from its `B` (with the `...` long name on the
    // line before) to its `E` spec.
    let s = span_of("list_sort_insertionSort", "rpg", "procedure");
    assert_eq!((s.start_line, s.end_line), (60, 176), "{s:?}");
    // Shell (an extensionless script found by its shebang) and R.
    spot("canonicalize", "shell", "function", "libexec/rbenv");
    spot("_rbenv", "shell", "function", "completions/rbenv.bash");
    spot("Standardize", "r", "function", "R/impact_misc.R");
    // Cross-repo, cross-language search works on real code.
    let hits = store.search(&Query::new("ITransport")).unwrap();
    let repos: BTreeSet<_> = hits.iter().filter_map(|h| h.repo.clone()).collect();
    assert!(
        repos.contains("rebus") && repos.contains("rebus-sqlserver"),
        "{repos:?}"
    );
    let mut q = Query::new("articles");
    q.language = Some("sql".into());
    let sql_hits = store.search(&q).unwrap();
    assert!(!sql_hits.is_empty());
    assert!(sql_hits
        .iter()
        .all(|h| h.repo.as_deref() == Some("conduit-sql")));
    // SQL `CREATE TABLE` statements are symbols.
    let mut q = graph_store::SymbolQuery::new("articles");
    q.language = Some("sql".into());
    let hits = store.search_symbols(&q).unwrap();
    assert!(
        hits.iter().any(|h| h.lang_kind.as_deref() == Some("table")),
        "{hits:?}"
    );
}

/// Classification spot-checks on real code: the tokenizer should keep string
/// literals, comments and identifiers apart in each language of the corpus.
#[test]
fn token_classes_are_sensible_on_real_code() {
    let classes = |repo: &str, file: &str| {
        let src = std::fs::read_to_string(corpus_dir().join(repo).join(file)).unwrap();
        tokenize(&src)
    };
    let sql = classes(
        "conduit-sql",
        "src/main/resources/db/migration/V1__create_tables.sql",
    );
    assert!(sql
        .iter()
        .any(|t| t.text.eq_ignore_ascii_case("create") && t.class == TokenClass::Identifier));
    let ts = classes(
        "conduit-ui",
        "src/app/features/article/services/articles.service.ts",
    );
    assert!(ts.iter().any(|t| t.text == "\"/articles\""
        || t.text == "'/articles'"
        || t.text.contains("/articles")));
    assert!(ts.iter().any(|t| t.class == TokenClass::Literal));
    let cs = classes("rebus", "Rebus/Transport/AbstractRebusTransport.cs");
    assert!(cs.iter().any(|t| t.class == TokenClass::Comment));
    assert!(cs
        .iter()
        .any(|t| t.text == "AbstractRebusTransport" && t.class == TokenClass::Identifier));
    // Assembly comments as the asm extractor's dialect classifies them.
    let asm = |repo: &str, file: &str| {
        let src = std::fs::read_to_string(corpus_dir().join(repo).join(file)).unwrap();
        shipped_registry().extract("asm", &src).tokens
    };
    // #197: an AT&T trailing `# comment` after code and an ARM32
    // `@ comment` are comments (pinned on real code).
    let att = asm("xv6-asm", "bootasm.S");
    let line16: Vec<_> = att.iter().filter(|t| t.span.start_line == 16).collect();
    assert_eq!(line16[0].text, "xorw");
    let hash = line16
        .iter()
        .find(|t| t.text.starts_with('#'))
        .expect("# on line 16");
    assert_eq!(hash.class, TokenClass::Comment);
    assert_eq!(hash.text.trim_end_matches('\r'), "# Set %ax to zero");
    let arm = asm("arm32-game", "game1/prompt.asm");
    let at = arm
        .iter()
        .find(|t| t.span.start_line == 15 && t.text.starts_with('@'))
        .expect("@ on line 15");
    assert_eq!(at.class, TokenClass::Comment);
    assert_eq!(at.text.trim_end_matches('\r'), "@ #0x0\t1");
    let sh = classes("rbenv", "libexec/rbenv");
    assert!(sh.iter().any(|t| t.class == TokenClass::Comment));
    assert!(sh
        .iter()
        .any(|t| t.text == "canonicalize" && t.class == TokenClass::Identifier));
    let r = classes("causalimpact", "R/impact_misc.R");
    assert!(r.iter().any(|t| t.class == TokenClass::Comment));
    assert!(r
        .iter()
        .any(|t| t.text == "Standardize" && t.class == TokenClass::Identifier));
}

/// A second `index` of the same corpus skips every file, changes nothing and
/// reports it; `--reindex` re-indexes them all. A `--force --prune` run alone
/// must not re-index.
#[test]
fn second_index_of_the_corpus_reports_everything_unchanged() {
    let m = manifest();
    let db = tempfile::tempdir().unwrap();
    let dbp = db.path().join("corpus.redb");
    let dbs = dbp.to_str().unwrap();
    let index = |extra: &[&str], org: &str, repo: &str| -> serde_json::Value {
        let dir = corpus_dir().join(repo);
        let mut args = vec!["--db", dbs, "index", "--org", org, "--repo", repo, "--json"];
        args.extend_from_slice(extra);
        args.push(dir.to_str().unwrap());
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .args(&args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    };
    let describe = || -> serde_json::Value {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
            .args(["--db", dbs, "describe", "--json"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    };
    let mut checked = 0;
    for app in m["applications"].as_array().unwrap() {
        let org = app["name"].as_str().unwrap();
        for repo in strings(&app["repos"]) {
            let first = index(&[], org, repo);
            assert_eq!(first["unchanged"], 0, "{repo}");
            let before = describe();
            let second = index(&["--prune"], org, repo);
            assert_eq!(describe(), before, "{repo}: second run changed the graph");
            assert_eq!(second["files"], first["files"], "{repo}");
            assert_eq!(second["unchanged"], second["files"], "{repo}");
            assert_eq!(second["symbols"], 0);
            assert_eq!(second["tokens"], 0);
            assert_eq!(second["pruned"], serde_json::json!([]));
            let forced = index(&["--prune", "--force"], org, repo);
            assert_eq!(forced["unchanged"], forced["files"], "{repo}");
            let forced = index(&["--reindex"], org, repo);
            assert_eq!(forced["unchanged"], 0, "{repo}");
            assert_eq!(describe(), before, "{repo}: reindex changed the totals");
            assert_eq!(forced["tokens"], first["tokens"], "{repo}");
            checked += 1;
        }
    }
    assert!(checked > 0);
}

/// The language-agnostic fallback tokenizer must not change for non-Rust
/// languages: the Rust-only raw/byte-string forms sit behind
/// `TokenizerOptions::rust_literals`. Pins a hash of the (text, class, span)
/// stream of every non-Rust corpus file, computed on the tokenizer before
/// raw-string support existed. If this fails, either the default tokenizer
/// changed (bump `TOKENIZER_VERSION`, re-pin) or the corpus did.
#[test]
fn non_rust_corpus_token_streams_are_unchanged() {
    const EXPECTED_FILES: usize = 758;
    const EXPECTED_HASH: u64 = 2544251198145975615;
    let (mut n, mut h) = (0usize, 0xcbf29ce484222325u64);
    for r in manifest()["repos"].as_array().unwrap() {
        let dir = corpus_dir().join(r["dir"].as_str().unwrap());
        for rel in files(&dir) {
            let src = std::fs::read_to_string(dir.join(&rel)).unwrap();
            if detect_language_from_content(&rel, &src) == "rust" {
                continue;
            }
            n += 1;
            for t in tokenize(&src) {
                let line = format!("{:?}|{:?}|{:?}\n", t.text, t.class, t.span);
                for b in line.bytes() {
                    h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    assert_eq!(
        (n, h),
        (EXPECTED_FILES, EXPECTED_HASH),
        "non-Rust corpus tokens changed"
    );
}

/// #72 scans ASP.NET `<% %>` code blocks with
/// `graph_lang_csharp::local_symbols`: every other corpus file's symbols
/// must be unchanged. Pins a hash of the (path, name, kind, lang_kind, span)
/// of every symbol the shipped extractors find in every non-ASPX corpus
/// file, computed before #72. If this fails, an extractor's symbols changed
/// (bump its version, re-pin) or the corpus did. Re-pinned for #269: C#
/// enum members became `Constant`/`enum_member` symbols, +26 (9 enums, all
/// in rebus), with every other symbol unchanged. Re-pinned again for #269:
/// Java enum constants (`enum_constant`) and TypeScript enum members
/// (`enum_member`) became `Constant` symbols, +5 (`CursorPager.Direction`'s
/// PREV/NEXT in conduit-api, `LoadingState`'s three in conduit-ui); with
/// those filtered out the old pin matched exactly. Re-pinned again for
/// #269: C/C++ enumerators (`enumerator`) and Rust enum variants
/// (`variant`) became `Constant` symbols, +18 (cjson's `patch_operation`,
/// 7; cxxopts' `ImplicitArgPolicy` and `PositionalMode`, 4; anyhow's
/// `ChainState` and three test enums, 7); with those filtered out the old
/// pin matched exactly. Re-pinned again for #429: Markdown headings and CSS
/// rules became symbols, +74 (72 `md` headings in the READMEs, LICENSE.md
/// and UPSTREAM.md files, 2 `css` rules in conduit-ui's
/// `home.component.css`); with the `md`, `rst`, `adoc`, `css` and `scss`
/// symbols filtered out the old pin matched exactly. Re-pinned again for
/// #432: JSON and TOML keys and tables became symbols, +107 (conduit-ui's
/// `package.json`, 55, and `angular.json`, 13; anyhow's `Cargo.toml`, 25,
/// and `tests/crate/Cargo.toml`, 14); with the `yaml`, `json`, `json5`,
/// `toml` and `ini` symbols filtered out the old pin matched exactly.
/// Re-pinned again for #435: XML, Makefile (and Dockerfile) symbols, +204
/// (the four `.csproj` files, 119: properties, package and project
/// references, compile items; conduit-data-access's eleven MyBatis mapper
/// `.xml` files, 60: `resultMap` / `select` / ... ids; hellosilicon's two
/// `makefile`s, 25; the two `web.config` files have no identifying
/// attributes); with the `xml`, `dockerfile` and `make` symbols filtered
/// out the old pin matched exactly. Re-pinned again (hash only, same 7,386
/// symbols) when the XML lang_kinds became a closed set (`element`, `item`,
/// `target`, `import`, ... instead of the element or item type): the hash
/// covers lang_kind. Re-pinned again for #438: GraphQL symbols, +106
/// (conduit-api's `schema.graphqls`: 23 types, inputs and a union, the
/// `schema` definition and 82 fields); with the `graphql` symbols filtered
/// out the old pin matched exactly. Re-pinned again for #473: names with a
/// `$`, -3 (conduit-ui: the fields `currentUser$` and `authState$` were
/// `currentUser` and `authState`; `canModify$ = inject(...).pipe(...)` and
/// `tags$ = inject(...).getAll().pipe(...)` are fields, where the calls in
/// them were five methods).
#[test]
fn non_aspx_corpus_symbols_are_unchanged() {
    const EXPECTED: (usize, usize, u64) = (787, 7489, 3245309936907945849);
    let registry = shipped_registry();
    let (mut n, mut syms, mut h) = (0usize, 0usize, 0xcbf29ce484222325u64);
    for r in manifest()["repos"].as_array().unwrap() {
        let dir = corpus_dir().join(r["dir"].as_str().unwrap());
        for rel in files(&dir) {
            let src = std::fs::read_to_string(dir.join(&rel)).unwrap();
            let lang = registry.detect_language(&rel, &src);
            if lang == "aspx" {
                continue;
            }
            n += 1;
            for s in registry.extract(&lang, &src).symbols {
                syms += 1;
                let line = format!(
                    "{rel}|{}|{:?}|{:?}|{:?}\n",
                    s.name, s.kind, s.lang_kind, s.span
                );
                for b in line.bytes() {
                    h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    assert_eq!((n, syms, h), EXPECTED, "non-ASPX corpus symbols changed");
}

/// ADR 0011 D7 CI regression check: on the vendored corpus, the infix
/// query `*get*` takes at most 10x as long as the prefix query `get*`
/// (median of 20 runs each, limit 50). It catches an accidental quadratic
/// path without depending on machine speed; the 50 ms p95 gate itself is
/// measured by hand on the readbench index.
#[test]
fn infix_symbol_search_is_within_10x_of_prefix() {
    let m = manifest();
    let db = tempfile::tempdir().unwrap();
    let dbp = db.path().join("corpus.redb");
    let dbs = dbp.to_str().unwrap();
    for app in m["applications"].as_array().unwrap() {
        let org = app["name"].as_str().unwrap();
        for repo in strings(&app["repos"]) {
            let dir = corpus_dir().join(repo);
            let o = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
                .args(["--db", dbs, "index", "--org", org, "--repo", repo])
                .arg(&dir)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
    }
    let s = V2Store::open(&dbp).unwrap();
    let median = |pattern: &str| -> (std::time::Duration, usize) {
        let mut q = graph_store::SymbolQuery::new(pattern);
        q.limit = Some(50);
        let n = s.search_symbols(&q).unwrap().len();
        let mut t: Vec<_> = (0..20)
            .map(|_| {
                let start = std::time::Instant::now();
                std::hint::black_box(s.search_symbols(&q).unwrap());
                start.elapsed()
            })
            .collect();
        t.sort();
        (t[10], n)
    };
    let (prefix, np) = median("get*");
    let (infix, ni) = median("*get*");
    assert!(np > 0 && ni >= np, "prefix {np} rows, infix {ni}");
    eprintln!("corpus: get* {prefix:?} ({np} rows), *get* {infix:?} ({ni} rows)");
    assert!(
        infix <= prefix * 10,
        "infix {infix:?} is more than 10x prefix {prefix:?}"
    );
}
